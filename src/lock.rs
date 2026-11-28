//! Lock screen backend: PAM authentication and logind integration.
//!
//! Shared by compositor-enforced lock frontends. PAM runs off the UI thread.

mod intent;
pub mod logind;
mod pam;

use std::{
    ffi::{CStr, CString},
    mem::MaybeUninit,
    path::Path,
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use async_channel::{Receiver, Sender};
use log::info;
use zeroize::Zeroizing;

pub use intent::LockIntent;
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

pub type AuthAnswer = Zeroizing<String>;

/// Work item for an attempt. The session can drain both answer slots even
/// while the worker holds or has yet to dequeue the item.
pub struct AuthRequest {
    generation: u64,
    initial: Receiver<AuthAnswer>,
    answers: Receiver<AuthAnswer>,
}

impl AuthRequest {
    pub fn new(generation: u64, password: AuthAnswer) -> (Self, AuthReply) {
        let (prefill, initial) = async_channel::bounded(1);
        let _ = prefill.try_send(password);
        let (sender, answers) = async_channel::bounded(1);
        (
            Self {
                generation,
                initial: initial.clone(),
                answers: answers.clone(),
            },
            AuthReply {
                sender,
                initial,
                pending: answers,
            },
        )
    }

    fn take_initial(&self) -> Option<AuthAnswer> {
        self.initial
            .try_recv()
            .ok()
            .filter(|answer| !answer.is_empty())
    }
}

/// The session owns this handle. Dropping it cancels prompt waits and
/// wipes unclaimed answers without waiting for NSS or PAM.
pub struct AuthReply {
    sender: Sender<AuthAnswer>,
    initial: Receiver<AuthAnswer>,
    pending: Receiver<AuthAnswer>,
}

impl AuthReply {
    pub fn try_send(&self, answer: AuthAnswer) -> bool {
        self.sender.try_send(answer).is_ok()
    }
}

impl Drop for AuthReply {
    fn drop(&mut self) {
        self.sender.close();
        // Both slots have capacity one, and neither has a producer now.
        drop(self.initial.try_recv());
        drop(self.pending.try_recv());
    }
}

pub struct AuthPrompt {
    pub message: String,
    pub echo: bool,
}

/// The frontend's authority to answer one PAM conversation. Dropping it
/// revokes outstanding answers, including a prefill still queued for NSS.
pub struct AuthAttempt {
    generation: u64,
    answers: AuthReply,
    prompt: Option<AuthPrompt>,
}

impl AuthAttempt {
    pub fn begin(answer: AuthAnswer) -> (AuthRequest, Self) {
        let generation = next_auth_generation();
        let (request, answers) = AuthRequest::new(generation, answer);
        (
            request,
            Self {
                generation,
                answers,
                prompt: None,
            },
        )
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn prompt(&self) -> Option<&AuthPrompt> {
        self.prompt.as_ref()
    }

    pub fn set_prompt(&mut self, prompt: AuthPrompt) -> bool {
        if self.prompt.is_some() {
            return false;
        }
        self.prompt = Some(prompt);
        true
    }

    pub fn answer(&mut self, answer: impl FnOnce() -> AuthAnswer) -> bool {
        self.prompt.take().is_some() && self.answers.try_send(answer())
    }
}

/// A message from the authentication worker for a given attempt.
pub enum AuthEvent {
    /// A `PAM_TEXT_INFO`/`PAM_ERROR_MSG` message arriving mid-attempt, for
    /// example `pam_u2f`'s "Please touch the device".
    Progress { generation: u64, message: String },
    /// One question awaiting one answer, including in multi-message batches.
    Prompt { generation: u64, prompt: AuthPrompt },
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

static USER_LABEL: OnceLock<String> = OnceLock::new();

/// Display only. NSS lookups can block, so the UI reads the worker's label.
pub fn user_label() -> &'static str {
    USER_LABEL.get().map_or("Session owner", String::as_str)
}

fn lookup_user() -> Option<CString> {
    let uid = unsafe { libc::getuid() };
    let name = resolve_user(uid, passwd_entry)?;
    USER_LABEL.get_or_init(|| name.to_string_lossy().into_owned());
    Some(name)
}

#[derive(Clone, Copy)]
enum UserKey<'a> {
    Uid(libc::uid_t),
    Name(&'a CStr),
}

fn resolve_user(
    uid: libc::uid_t,
    mut lookup: impl FnMut(UserKey<'_>) -> Option<(libc::uid_t, CString)>,
) -> Option<CString> {
    let (found_uid, name) = lookup(UserKey::Uid(uid))?;
    if found_uid != uid || name.is_empty() {
        return None;
    }
    // NSS can serve the same name from two databases. PAM starts with a
    // name, so reject collisions and aliases that wouldn't select this UID.
    let (named_uid, named_user) = lookup(UserKey::Name(&name))?;
    (named_uid == uid && named_user == name).then_some(name)
}

fn passwd_entry(key: UserKey<'_>) -> Option<(libc::uid_t, CString)> {
    let mut buffer = vec![0; 1024];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = ptr::null_mut();
        // SAFETY: the calls write to our entry and buffer, which live
        // through the copy of pw_name below. No shared passwd storage.
        let status = unsafe {
            match key {
                UserKey::Uid(uid) => libc::getpwuid_r(
                    uid,
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut result,
                ),
                UserKey::Name(name) => libc::getpwnam_r(
                    name.as_ptr(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut result,
                ),
            }
        };
        if status == libc::ERANGE {
            let size = buffer.len();
            buffer.try_reserve_exact(size).ok()?;
            buffer.resize(size.checked_mul(2)?, 0);
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }
        // SAFETY: success with a non-null result initialized the entry.
        let entry = unsafe { entry.assume_init() };
        if entry.pw_name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(entry.pw_name) };
        return Some((entry.pw_uid, name.to_owned()));
    }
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
) -> Sender<AuthRequest> {
    let (sender, receiver) = auth_request_queue();
    // A PAM module may block on hardware or policy even after cancellation.
    // Do not join it on the GTK thread during shutdown.
    thread::spawn(move || {
        let _ = lookup_user();
        while let Ok(request) = receiver.recv_blocking() {
            if request.answers.is_closed() {
                continue;
            }
            let generation = request.generation;
            // Resolve the UID for every attempt so transient NSS failures
            // recover and an old account name is never used for PAM.
            let outcome = if let Some(user) = lookup_user() {
                pam::authenticate(service, &user, request, &events)
            } else {
                drop(request);
                Outcome::Failed("cannot resolve the account for the session UID".to_owned())
            };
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
    sender
}

fn auth_request_queue() -> (Sender<AuthRequest>, Receiver<AuthRequest>) {
    async_channel::bounded(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::{Zeroize, ZeroizeOnDrop};

    #[test]
    fn owned_answer_wipes_the_original_allocation() {
        fn requires_wipe_on_drop<T: ZeroizeOnDrop>(_: &T) {}
        let (request, _reply) = AuthRequest::new(
            next_auth_generation(),
            Zeroizing::new("test password".to_owned()),
        );
        let mut answer = request.take_initial().unwrap();
        requires_wipe_on_drop(&answer);
        let address = answer.as_ptr().addr();
        let length = answer.len();
        let capacity = answer.capacity();
        answer.zeroize();
        assert!(answer.is_empty());
        assert_eq!(answer.capacity(), capacity);
        assert_eq!(answer.as_ptr().addr(), address);
        // SAFETY: String::zeroize retains the allocation, overwriting all of
        // its capacity before clearing its length. The original initialized
        // bytes remain readable until answer is dropped below.
        let bytes = unsafe { std::slice::from_raw_parts(answer.as_ptr(), length) };
        assert!(bytes.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn cancellation_clears_secrets_and_keeps_only_the_newest_pending_attempt() {
        let (sender, receiver) = auth_request_queue();
        let (first, first_reply) = AuthRequest::new(
            next_auth_generation(),
            Zeroizing::new("first password".to_owned()),
        );
        assert!(sender.force_send(first).unwrap().is_none());
        // Model a worker that dequeued the request and then blocked in NSS.
        let worker_held = receiver.try_recv().unwrap();
        let (queued, queued_reply) = AuthRequest::new(
            next_auth_generation(),
            Zeroizing::new("queued password".to_owned()),
        );
        let queued_id = queued.generation;
        let queued_initial = queued.initial.clone();
        let queued_answers = queued.answers.clone();
        assert!(sender.force_send(queued).unwrap().is_none());
        // Model an answer racing with cancellation before the worker reads it.
        assert!(queued_reply.try_send(Zeroizing::new("queued follow-up".to_owned())));
        drop(first_reply);
        drop(queued_reply);
        assert!(worker_held.answers.is_closed());
        assert!(worker_held.initial.is_empty());
        assert!(queued_initial.is_empty());
        assert!(queued_answers.is_empty());
        assert!(queued_answers.is_closed());
        assert_eq!(receiver.len(), 1);

        let new_id = next_auth_generation();
        let (renewed, renewed_reply) =
            AuthRequest::new(new_id, Zeroizing::new("renewed password".to_owned()));
        let evicted = sender.force_send(renewed).unwrap().unwrap();
        assert_eq!(evicted.generation, queued_id);
        assert!(evicted.take_initial().is_none());
        drop(worker_held);

        let worker_resumed = receiver.try_recv().unwrap();
        assert_eq!(worker_resumed.generation, new_id);
        assert_eq!(
            &**worker_resumed.take_initial().unwrap(),
            "renewed password"
        );
        assert!(renewed_reply.try_send(Zeroizing::new("new follow-up".to_owned())));
        assert_eq!(
            &**worker_resumed.answers.try_recv().unwrap(),
            "new follow-up"
        );
        assert!(receiver.is_empty());
    }

    #[test]
    fn late_auth_events_cannot_authorize_a_replacement_session() {
        let (sender, receiver) = async_channel::unbounded();
        let old_attempt = next_auth_generation();
        // Model a slow worker asking and completing after the old session was discarded.
        sender
            .try_send(AuthEvent::Prompt {
                generation: old_attempt,
                prompt: AuthPrompt {
                    message: "Old question".to_owned(),
                    echo: true,
                },
            })
            .unwrap();
        sender
            .try_send(AuthEvent::Result {
                generation: old_attempt,
                outcome: Outcome::Granted,
            })
            .unwrap();
        assert!(!auth_event_is_current(0, false, old_attempt));
        let new_attempt = next_auth_generation();
        for _ in 0..2 {
            let generation = match receiver.try_recv().unwrap() {
                AuthEvent::Prompt { generation, .. } | AuthEvent::Result { generation, .. } => {
                    generation
                }
                _ => panic!("expected an old prompt or verdict"),
            };
            assert!(!auth_event_is_current(new_attempt, true, generation));
        }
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
    fn conflicting_nss_entries_and_canonicalized_names_fail_closed() {
        for (reverse_uid, reverse_name) in [(1001, c"owner"), (1000, c"Owner")] {
            let resolved = resolve_user(1000, |key| match key {
                UserKey::Uid(1000) => Some((1000, c"owner".to_owned())),
                UserKey::Name(name) => {
                    assert_eq!(name, c"owner");
                    Some((reverse_uid, reverse_name.to_owned()))
                }
                _ => panic!("unexpected UID query"),
            });
            assert!(resolved.is_none());
        }
    }

    #[test]
    fn transient_reverse_lookup_failure_is_retried_on_the_next_attempt() {
        let mut reverse_calls = 0;
        let mut lookup = |key: UserKey<'_>| match key {
            UserKey::Uid(1000) => Some((1000, c"owner\xff".to_owned())),
            UserKey::Name(name) => {
                assert_eq!(name, c"owner\xff");
                reverse_calls += 1;
                (reverse_calls > 1).then(|| (1000, c"owner\xff".to_owned()))
            }
            _ => panic!("unexpected UID query"),
        };
        assert_eq!(resolve_user(1000, &mut lookup), None);
        assert_eq!(
            resolve_user(1000, &mut lookup),
            Some(c"owner\xff".to_owned())
        );
        assert_eq!(reverse_calls, 2);
    }
}
