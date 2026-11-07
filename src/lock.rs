//! Lock screen backend: PAM authentication and the blurred backdrop.
//!
//! The UI half lives in [`crate::ui::lock`]. This module owns everything
//! that must not run on the GTK main thread.

pub mod backdrop;
pub mod logind;
mod pam;

use std::{
    ffi::CStr,
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use async_channel::Sender;
use log::{info, warn};
use zeroize::{Zeroize, ZeroizeOnDrop};

pub use pam::Outcome;

/// Process-wide IDs must never repeat, even when a lock session is replaced
/// while the persistent PAM worker is still handling its previous request.
pub(crate) fn next_auth_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(1)
    })
    .expect("authentication attempt IDs exhausted")
}

pub(crate) fn auth_event_is_current(current: u64, busy: bool, incoming: u64) -> bool {
    busy && current != 0 && current == incoming
}

/// Written by an administrator who wants the lock screen to use a stack
/// other than `login` -- for example one that adds `pam_fprintd` but omits
/// the session modules `login` runs.
const MITHSHELL_SERVICE_FILE: &str = "/etc/pam.d/mithshell";

/// A password submitted from the lock screen.
///
/// `generation` lets the UI discard the answer to an attempt it has already
/// abandoned (for example because the session was torn down while a slow
/// PAM module was still deliberating).
///
/// This request owns the secret and wipes it on drop, including when a send
/// fails or a queued request is discarded without being authenticated.
pub struct AuthRequest {
    pub generation: u64,
    pub password: String,
}

impl Zeroize for AuthRequest {
    fn zeroize(&mut self) {
        self.password.zeroize();
    }
}

impl Drop for AuthRequest {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for AuthRequest {}

/// A message from the authentication worker for a given attempt.
pub enum AuthEvent {
    /// A `PAM_TEXT_INFO`/`PAM_ERROR_MSG` message arriving mid-attempt, for
    /// example `pam_u2f`'s "Please touch the device". Zero or more of these
    /// precede the terminal `Result` for the same generation.
    Progress { generation: u64, message: String },
    /// PAM's final verdict on the attempt.
    Result { generation: u64, outcome: Outcome },
}

/// The PAM service the lock screen authenticates against.
///
/// Prefers `/etc/pam.d/mithshell` when the administrator has written one,
/// and otherwise inherits `login`, which every distribution ships and which
/// already has the right stack for "prove you are the console user" --
/// including `pam_faillock` rate limiting and whatever fingerprint or
/// smartcard modules are configured system-wide.
///
/// Resolved once per process and cached. The authentication stack a lock
/// screen uses is a security boundary; letting it change underneath a
/// running daemon (via `mithshell reload`, or by dropping a file into
/// `/etc/pam.d` while the shell is up) would be a way to weaken it without
/// restarting anything.
pub fn service_name(configured: Option<&str>) -> &'static str {
    static SERVICE: OnceLock<&'static str> = OnceLock::new();

    SERVICE.get_or_init(|| {
        if let Some(name) = configured {
            // An explicit override is honoured verbatim; validating it here
            // would only mask a typo until the user is already locked out.
            info!("lock screen will authenticate against the `{name}` PAM service (configured)");
            return Box::leak(name.to_owned().into_boxed_str());
        }
        if Path::new(MITHSHELL_SERVICE_FILE).exists() {
            info!("lock screen will authenticate against the `mithshell` PAM service");
            "mithshell"
        } else {
            info!("no {MITHSHELL_SERVICE_FILE}; lock screen inherits the `login` PAM service");
            "login"
        }
    })
}

/// The name of the user who owns this session.
///
/// Read from the passwd database rather than `$USER`, which is inherited
/// from the environment and therefore attacker-controllable in a way that
/// would let someone point the lock screen at a different account.
pub fn current_user() -> String {
    static USER: OnceLock<String> = OnceLock::new();

    USER.get_or_init(|| {
        // SAFETY: `getuid` is always successful, and `getpwuid` returns
        // either null or a pointer to a static entry valid until the next
        // passwd call. We copy the name out immediately.
        let name = unsafe {
            let entry = libc::getpwuid(libc::getuid());
            if entry.is_null() || (*entry).pw_name.is_null() {
                None
            } else {
                Some(
                    CStr::from_ptr((*entry).pw_name)
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        };
        name.unwrap_or_else(|| {
            warn!("no passwd entry for the current uid; falling back to $USER");
            std::env::var("USER").unwrap_or_else(|_| "unknown".to_owned())
        })
    })
    .clone()
}

/// Spawns the authentication worker.
///
/// One long-lived thread rather than a thread per attempt: PAM modules keep
/// per-process state (`pam_faillock` tally files, PKCS#11 sessions) and are
/// happier being driven serially. Serialising also means a user mashing
/// Enter cannot spawn a pile of threads each sleeping out its own
/// `FAIL_DELAY`.
pub fn start_authenticator(
    service: &'static str,
    events: Sender<AuthEvent>,
) -> (Sender<AuthRequest>, JoinHandle<()>) {
    let (sender, receiver) = async_channel::unbounded::<AuthRequest>();
    let handle = thread::spawn(move || {
        let user = current_user();
        while let Ok(request) = receiver.recv_blocking() {
            let generation = request.generation;
            let progress_events = events.clone();
            let outcome = pam::authenticate(service, &user, &request.password, &mut |message| {
                let _ = progress_events.send_blocking(AuthEvent::Progress {
                    generation,
                    message,
                });
            });
            // Wipe before publishing the verdict, not at the end of the loop.
            drop(request);
            if events
                .send_blocking(AuthEvent::Result {
                    generation,
                    outcome,
                })
                .is_err()
            {
                break;
            }
        }
    });
    (sender, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_password_wiped(mut request: AuthRequest) {
        fn requires_wipe_on_drop<T: ZeroizeOnDrop>(_: &T) {}
        requires_wipe_on_drop(&request);
        let address = request.password.as_ptr().addr();
        let length = request.password.len();
        let capacity = request.password.capacity();
        request.zeroize();
        assert!(request.password.is_empty());
        assert_eq!(request.password.capacity(), capacity);
        assert_eq!(request.password.as_ptr().addr(), address);
        // SAFETY: String::zeroize retains the allocation, overwriting all of
        // its capacity before clearing its length. The original initialized
        // bytes remain readable until request is dropped below.
        let bytes = unsafe { std::slice::from_raw_parts(request.password.as_ptr(), length) };
        assert!(bytes.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn owned_request_wipes_the_original_password_allocation() {
        assert_password_wiped(AuthRequest {
            generation: next_auth_generation(),
            password: "test password".to_owned(),
        });
    }

    #[test]
    fn rejected_and_queued_requests_retain_zeroizing_ownership() {
        let (sender, receiver) = async_channel::unbounded();
        sender
            .try_send(AuthRequest {
                generation: next_auth_generation(),
                password: "queued password".to_owned(),
            })
            .unwrap();
        receiver.close();
        let rejected = sender
            .try_send(AuthRequest {
                generation: next_auth_generation(),
                password: "rejected password".to_owned(),
            })
            .unwrap_err()
            .into_inner();
        assert_password_wiped(rejected);
        assert_password_wiped(receiver.try_recv().unwrap());
    }

    #[test]
    fn late_auth_events_cannot_authorize_a_replacement_session() {
        let (sender, receiver) = async_channel::unbounded();
        let old_attempt = next_auth_generation();
        // Model a slow worker completing after the old session was discarded.
        sender
            .try_send(AuthEvent::Result {
                generation: old_attempt,
                outcome: Outcome::Granted,
            })
            .unwrap();
        assert!(!auth_event_is_current(0, false, old_attempt));
        let new_attempt = next_auth_generation();
        let AuthEvent::Result { generation, .. } = receiver.try_recv().unwrap() else {
            panic!("expected a fake authentication result");
        };
        assert!(!auth_event_is_current(new_attempt, true, generation));
        assert!(auth_event_is_current(new_attempt, true, new_attempt));
        // Once resolved, duplicate results/progress are no longer authoritative.
        assert!(!auth_event_is_current(new_attempt, false, new_attempt));
        assert!(next_auth_generation() > new_attempt);
    }

    /// `service_name` caches in a process-wide `OnceLock`, so the override
    /// and detection paths cannot be asserted independently from the same
    /// test binary. Assert the invariant that holds either way.
    #[test]
    fn resolves_a_non_empty_pam_service() {
        let service = service_name(None);
        assert!(!service.is_empty());
        assert_eq!(service_name(Some("sudo")), service, "resolution is cached");
    }

    #[test]
    fn current_user_is_not_empty() {
        assert!(!current_user().is_empty());
    }
}
