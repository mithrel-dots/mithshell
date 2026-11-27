//! Minimal, hardened PAM client used by the lock screen.
//!
//! Everything here runs on a dedicated worker thread (never the GTK main
//! thread) because PAM modules are free to block for seconds -- `pam_unix`
//! alone sleeps for `FAIL_DELAY` after a bad password.
//!
//! The release profile builds with `panic = "abort"`, so a panic inside the
//! `extern "C"` conversation callback would take the whole shell down and
//! leave the user staring at a locked screen they cannot dismiss. Keep
//! fallible C allocations and malformed messages out of panic paths.

use std::{
    ffi::{CStr, CString},
    mem, ptr,
};

use async_channel::Sender;
use libc::{c_char, c_int, c_void};
use log::{debug, warn};
use pam_sys::{
    raw,
    types::{
        PamConversation, PamFlag, PamHandle, PamItemType, PamMessage, PamMessageStyle, PamResponse,
        PamReturnCode,
    },
    wrapped,
};
use zeroize::Zeroize;

use super::{AuthAnswer, AuthEvent, AuthPrompt, AuthRequest};

/// A module asking more questions than this in a single conversation turn is
/// a bug (or an attack); refuse rather than allocate an unbounded array.
const MAX_MESSAGES: usize = 32;

/// The result of one full authenticate + account-management cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The user proved their identity and the account is in good standing.
    Granted,
    /// PAM said no. The string is safe to show on the lock screen.
    Denied(String),
    /// PAM could not reach a verdict (misconfigured stack, no service file,
    /// module crash). Distinguished from `Denied` because it must never be
    /// treated as a reason to keep retrying the same password.
    Failed(String),
}

/// Application data handed to the conversation callback through `data_ptr`.
struct Conversation<'a> {
    request: AuthRequest,
    events: &'a Sender<AuthEvent>,
    /// `PAM_ERROR_MSG` text, shown to the user verbatim when the attempt fails.
    errors: Vec<String>,
    failed: bool,
}

impl Conversation<'_> {
    fn stopped(&self) -> bool {
        self.failed || self.request.answers.is_closed() || self.events.is_closed()
    }

    fn answer(&mut self, echo: bool, text: *const c_char) -> Option<AuthAnswer> {
        if self.stopped() {
            return None;
        }
        if !echo && let Some(answer) = self.request.take_initial() {
            return (!self.stopped()).then_some(answer);
        }
        // SAFETY: the pointer came from the current PAM message.
        let message = unsafe { read_c_string(text) };
        self.events
            .send_blocking(AuthEvent::Prompt {
                generation: self.request.generation,
                prompt: AuthPrompt { message, echo },
            })
            .ok()?;
        let answer = self.request.answers.recv_blocking().ok()?;
        // Closing an async-channel does not discard a queued answer.
        (!self.stopped()).then_some(answer)
    }

    fn progress(&mut self, text: *const c_char, error: bool) {
        // SAFETY: the pointer came from the current PAM message.
        let message = unsafe { read_c_string(text) };
        if !message.is_empty() {
            if error {
                self.errors.push(message.clone());
            }
            let _ = self.events.send_blocking(AuthEvent::Progress {
                generation: self.request.generation,
                message,
            });
        }
    }
}

/// Copies a NUL-terminated PAM string into an owned `String`, lossily.
///
/// # Safety
///
/// `ptr` must be null or point to a valid NUL-terminated C string.
unsafe fn read_c_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .trim()
        .to_owned()
}

/// Releases a partially built response array using the same allocator PAM
/// would have used, so an early return never leaks.
///
/// # Safety
///
/// `responses` must come from `libc::calloc` with room for `count` entries,
/// and every non-null `resp` field must come from `libc::strndup`.
unsafe fn free_responses(responses: *mut PamResponse, count: usize) {
    for index in 0..count {
        // SAFETY: `index < count` and the array was calloc'd with `count` slots.
        let slot = unsafe { &mut *responses.add(index) };
        if !slot.resp.is_null() {
            // SAFETY: strndup allocated these initialized, writable bytes.
            // On success PAM owns this memory; on failure it remains ours.
            unsafe {
                std::slice::from_raw_parts_mut(slot.resp.cast::<u8>(), libc::strlen(slot.resp))
                    .zeroize();
                libc::free(slot.resp.cast::<c_void>());
            }
        }
    }
    unsafe { libc::free(responses.cast::<c_void>()) };
}

/// The PAM conversation function.
///
/// May block the worker waiting for a single reply, never the GTK thread.
///
/// # Safety
///
/// Called by libpam with the ABI described in `pam_conv(3)`.
extern "C" fn converse(
    num_msg: c_int,
    msg: *mut *mut PamMessage,
    out: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    // Leave the caller's out-parameter in a defined state before any early
    // return; libpam does not promise to have zeroed it.
    if !out.is_null() {
        unsafe { *out = ptr::null_mut() };
    }
    if appdata.is_null() {
        return PamReturnCode::CONV_ERR as c_int;
    }

    // SAFETY: `authenticate` passes a pointer to a live `Conversation` that
    // outlives the `pam_start`/`pam_end` pair, and libpam only calls the
    // conversation function from within those calls, on this same thread.
    let data = unsafe { &mut *appdata.cast::<Conversation<'_>>() };
    if out.is_null() || msg.is_null() || num_msg <= 0 || num_msg as usize > MAX_MESSAGES {
        data.failed = true;
        return PamReturnCode::CONV_ERR as c_int;
    }
    if data.stopped() {
        return PamReturnCode::CONV_ERR as c_int;
    }

    let count = num_msg as usize;
    // PAM frees this array with `free()`, so it must come from the C allocator.
    let responses =
        unsafe { libc::calloc(count, mem::size_of::<PamResponse>()) }.cast::<PamResponse>();
    if responses.is_null() {
        data.failed = true;
        return PamReturnCode::BUF_ERR as c_int;
    }

    match unsafe { fill_responses(data, msg, responses, count) } {
        Ok(()) => {
            unsafe { *out = responses };
            PamReturnCode::SUCCESS as c_int
        }
        Err(code) => {
            data.failed = true;
            unsafe { free_responses(responses, count) };
            code as c_int
        }
    }
}

/// # Safety
///
/// `msg` and `responses` are Linux-PAM's message and response arrays, with
/// `count` entries. Callers must free partially filled responses on error.
unsafe fn fill_responses(
    data: &mut Conversation<'_>,
    msg: *mut *mut PamMessage,
    responses: *mut PamResponse,
    count: usize,
) -> Result<(), PamReturnCode> {
    for index in 0..count {
        // SAFETY: Linux-PAM passes an array of `count` message pointers.
        let message = unsafe { *msg.add(index) };
        if message.is_null() {
            return Err(PamReturnCode::CONV_ERR);
        }
        // SAFETY: non-null message pointers reference a valid `pam_message`.
        let message = unsafe { &*message };

        let echo = match message.msg_style {
            style if style == PamMessageStyle::PROMPT_ECHO_OFF as c_int => false,
            style if style == PamMessageStyle::PROMPT_ECHO_ON as c_int => true,
            style
                if style == PamMessageStyle::TEXT_INFO as c_int
                    || style == PamMessageStyle::ERROR_MSG as c_int =>
            {
                data.progress(message.msg, style == PamMessageStyle::ERROR_MSG as c_int);
                // A zeroed response is correct for informational messages.
                continue;
            }
            _ => return Err(PamReturnCode::CONV_ERR),
        };

        let answer = data
            .answer(echo, message.msg)
            .ok_or(PamReturnCode::CONV_ERR)?;
        if answer.as_bytes().contains(&0) {
            return Err(PamReturnCode::CONV_ERR);
        }
        // strndup reads at most len bytes, adds a NUL and uses PAM's C
        // allocator. This avoids a second Rust-owned secret in a CString.
        let source = if answer.is_empty() {
            c"".as_ptr()
        } else {
            answer.as_ptr().cast()
        };
        let copy = unsafe { libc::strndup(source, answer.len()) };
        if copy.is_null() {
            return Err(PamReturnCode::BUF_ERR);
        }
        // SAFETY: `index < count`, so this slot is inside the calloc'd array.
        unsafe { (*responses.add(index)).resp = copy };
    }

    if data.stopped() {
        return Err(PamReturnCode::CONV_ERR);
    }
    Ok(())
}

/// Runs one authentication attempt against `service` for `user`.
///
/// Blocking: PAM can delay failed attempts or wait for input or hardware.
pub fn authenticate(
    service: &str,
    user: &CStr,
    request: AuthRequest,
    events: &Sender<AuthEvent>,
) -> Outcome {
    let Ok(service_c) = CString::new(service) else {
        return Outcome::Failed("PAM service contains a NUL byte".to_owned());
    };

    let mut data = Conversation {
        request,
        events,
        errors: Vec::new(),
        failed: false,
    };
    if data.stopped() {
        return conversation_failed();
    }
    // Access the context through this pointer between calls: PAM may
    // mutably borrow it in the callback during any call on the handle.
    let data = &raw mut data;
    let stopped = || unsafe { (*data).stopped() };
    let failure_text = |pam, status| unsafe { describe(pam, status, &(*data).errors) };
    let conversation = PamConversation {
        conv: Some(converse),
        data_ptr: data.cast::<c_void>(),
    };

    let mut handle: *const PamHandle = ptr::null();
    // SAFETY: pass the original NSS bytes, and keep both C strings and the
    // conversation alive through pam_start.
    let started = PamReturnCode::from(unsafe {
        raw::pam_start(
            service_c.as_ptr(),
            user.as_ptr(),
            &conversation,
            &mut handle,
        )
    });
    if started != PamReturnCode::SUCCESS || handle.is_null() {
        return Outcome::Failed(format!(
            "pam_start for service `{service}` failed: {started:?}"
        ));
    }

    // SAFETY: `pam_start` returned SUCCESS with a non-null handle, and the
    // handle stays valid until the `pam_end` below.
    let pam = unsafe { &mut *handle.cast_mut() };

    // DISALLOW_NULL_AUTHTOK: never let an account with an empty password
    // unlock the screen, regardless of what the inherited stack permits.
    let auth = wrapped::authenticate(pam, PamFlag::DISALLOW_NULL_AUTHTOK);
    // If hardware authenticated without a prompt, don't reuse the original
    // entry for a new prompt during account management or credential refresh.
    drop(unsafe { (*data).request.take_initial() });
    // `pam_end` wants the status of the last call made on the handle.
    let mut last = auth;
    let outcome = if stopped() {
        conversation_failed()
    } else if auth != PamReturnCode::SUCCESS {
        Outcome::Denied(failure_text(&mut *pam, auth))
    } else if !matches_user(pam, user) {
        user_changed()
    } else {
        // Authentication only proves identity. `pam_acct_mgmt` is what
        // catches expired, disabled, or time-restricted accounts.
        let account = wrapped::acct_mgmt(pam, PamFlag::DISALLOW_NULL_AUTHTOK);
        last = account;
        match account {
            PamReturnCode::SUCCESS if stopped() => conversation_failed(),
            PamReturnCode::SUCCESS if !matches_user(pam, user) => user_changed(),
            PamReturnCode::SUCCESS => {
                // Best effort: refresh Kerberos tickets and friends so a
                // long lock does not leave stale credentials behind.
                let refreshed = wrapped::setcred(pam, PamFlag::REFRESH_CRED);
                last = refreshed;
                if refreshed != PamReturnCode::SUCCESS {
                    debug!("pam_setcred(REFRESH_CRED) returned {refreshed:?}");
                }
                if matches_user(pam, user) {
                    Outcome::Granted
                } else {
                    user_changed()
                }
            }
            PamReturnCode::NEW_AUTHTOK_REQD => {
                Outcome::Denied("password has expired; log in on a TTY to change it".to_owned())
            }
            other => Outcome::Denied(failure_text(&mut *pam, other)),
        }
    };

    let ended = wrapped::end(pam, last);
    if ended != PamReturnCode::SUCCESS {
        warn!("pam_end returned {ended:?}");
    }
    if stopped() {
        conversation_failed()
    } else {
        outcome
    }
}

fn conversation_failed() -> Outcome {
    Outcome::Failed("PAM conversation ended before authentication completed".to_owned())
}

// PAM modules can replace PAM_USER, but the lock may only authenticate
// the passwd account selected by the session UID.
fn matches_user(pam: &PamHandle, expected: &CStr) -> bool {
    let mut actual = ptr::null();
    wrapped::get_item(pam, PamItemType::USER, &mut actual) == PamReturnCode::SUCCESS
        && !actual.is_null()
        // SAFETY: a successful PAM_USER lookup gives a borrowed C string.
        && unsafe { CStr::from_ptr(actual.cast()) } == expected
}

fn user_changed() -> Outcome {
    Outcome::Failed("PAM did not preserve the session account".to_owned())
}

/// Builds a user-facing message for a failure code.
///
/// Prefers text the stack produced itself (`pam_faillock` counts down
/// remaining attempts this way), and falls back to `pam_strerror`.
fn describe(pam: &mut PamHandle, code: PamReturnCode, errors: &[String]) -> String {
    if let Some(message) = errors.iter().find(|message| !message.is_empty()) {
        return message.clone();
    }
    match code {
        PamReturnCode::AUTH_ERR | PamReturnCode::PERM_DENIED => "Incorrect password".to_owned(),
        PamReturnCode::MAXTRIES => "Too many attempts; try again later".to_owned(),
        PamReturnCode::USER_UNKNOWN => "Unknown user".to_owned(),
        PamReturnCode::ACCT_EXPIRED => "Account has expired".to_owned(),
        PamReturnCode::CRED_EXPIRED => "Credentials have expired".to_owned(),
        PamReturnCode::ABORT => "Authentication aborted".to_owned(),
        code => wrapped::strerror(pam, code).map_or_else(
            || format!("Authentication failed ({code:?})"),
            str::to_owned,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PamMessageStyle::{ERROR_MSG, PROMPT_ECHO_OFF, PROMPT_ECHO_ON, TEXT_INFO};
    use async_channel::Receiver;

    fn secret(answer: &str) -> AuthAnswer {
        AuthAnswer::new(answer.to_owned())
    }

    #[test]
    fn rejects_embedded_nul_bytes() {
        let (request, _reply) = AuthRequest::new(1, secret("initial"));
        let (events, _receive) = async_channel::unbounded();
        assert!(matches!(
            authenticate("log\0in", c"user", request, &events),
            Outcome::Failed(_)
        ));
    }

    fn fake_turn(
        data: &mut Conversation<'_>,
        messages: &[(PamMessageStyle, &CStr)],
    ) -> Result<Vec<Option<String>>, PamReturnCode> {
        let mut messages: Vec<_> = messages
            .iter()
            .map(|&(style, text)| PamMessage {
                msg_style: style as c_int,
                msg: text.as_ptr(),
            })
            .collect();
        let mut pointers: Vec<_> = messages.iter_mut().map(ptr::from_mut).collect();
        let mut out = ptr::null_mut();
        let status = PamReturnCode::from(converse(
            pointers.len().try_into().unwrap(),
            pointers.as_mut_ptr(),
            &mut out,
            ptr::from_mut(data).cast(),
        ));
        if status != PamReturnCode::SUCCESS {
            assert!(out.is_null());
            return Err(status);
        }
        assert!(!out.is_null());
        // SAFETY: success passed ownership of a complete response array to us.
        let answers = unsafe {
            let answers = std::slice::from_raw_parts(out, messages.len())
                .iter()
                .map(|response| {
                    assert_eq!(response.resp_retcode, 0);
                    (!response.resp.is_null())
                        .then(|| CStr::from_ptr(response.resp).to_str().unwrap().to_owned())
                })
                .collect();
            free_responses(out, messages.len());
            answers
        };
        Ok(answers)
    }

    fn expect_prompt(events: &Receiver<AuthEvent>, id: u64, message: &str, echo: bool) {
        let AuthEvent::Prompt { generation, prompt } = events.recv_blocking().unwrap() else {
            panic!("expected a PAM prompt");
        };
        assert_eq!(generation, id);
        assert_eq!(prompt.message, message);
        assert_eq!(prompt.echo, echo);
    }

    fn expect_progress(events: &Receiver<AuthEvent>, id: u64, expected: &str) {
        let AuthEvent::Progress {
            generation,
            message,
        } = events.recv_blocking().unwrap()
        else {
            panic!("expected live PAM status");
        };
        assert_eq!(generation, id);
        assert_eq!(message, expected);
    }

    #[test]
    fn mixed_pam_batch_and_later_turn_get_distinct_answers() {
        let (request, reply) = AuthRequest::new(1, secret("initial"));
        let (events, receive) = async_channel::unbounded();
        let worker = std::thread::spawn(move || {
            let mut data = Conversation {
                request,
                events: &events,
                errors: Vec::new(),
                failed: false,
            };
            assert_eq!(
                fake_turn(
                    &mut data,
                    &[
                        (TEXT_INFO, c"Touch your token"),
                        (PROMPT_ECHO_OFF, c"Password:"),
                        (PROMPT_ECHO_ON, c"Token name:"),
                        (ERROR_MSG, c"One attempt remaining"),
                        (PROMPT_ECHO_OFF, c"One-time code:"),
                    ],
                ),
                Ok(vec![
                    None,
                    Some("initial".to_owned()),
                    Some("visible".to_owned()),
                    None,
                    Some("otp".to_owned()),
                ]),
            );
            assert_eq!(data.errors, ["One attempt remaining"]);
            assert_eq!(
                fake_turn(&mut data, &[(PROMPT_ECHO_OFF, c"Recovery code:")]),
                Ok(vec![Some("recovery".to_owned())]),
            );
        });
        expect_progress(&receive, 1, "Touch your token");
        expect_prompt(&receive, 1, "Token name:", true);
        assert!(reply.try_send(secret("visible")));
        expect_progress(&receive, 1, "One attempt remaining");
        expect_prompt(&receive, 1, "One-time code:", false);
        assert!(reply.try_send(secret("otp")));
        expect_prompt(&receive, 1, "Recovery code:", false);
        assert!(reply.try_send(secret("recovery")));
        worker.join().unwrap();
    }

    #[test]
    fn blank_initial_submission_keeps_hardware_progress_and_waits_for_fallback_answer() {
        let (request, reply) = AuthRequest::new(2, secret(""));
        let (events, receive) = async_channel::unbounded();
        let worker = std::thread::spawn(move || {
            let mut data = Conversation {
                request,
                events: &events,
                errors: Vec::new(),
                failed: false,
            };
            assert_eq!(
                fake_turn(&mut data, &[(TEXT_INFO, c"Touch your token")]),
                Ok(vec![None]),
            );
            assert_eq!(
                fake_turn(&mut data, &[(PROMPT_ECHO_OFF, c"Password or TOTP:")]),
                Ok(vec![Some("fallback".to_owned())]),
            );
        });
        expect_progress(&receive, 2, "Touch your token");
        expect_prompt(&receive, 2, "Password or TOTP:", false);
        assert!(reply.try_send(secret("fallback")));
        worker.join().unwrap();
    }

    #[test]
    fn closing_reply_channel_aborts_a_partially_answered_turn() {
        let (request, reply) = AuthRequest::new(3, secret("initial"));
        let (events, receive) = async_channel::unbounded();
        let worker = std::thread::spawn(move || {
            let mut data = Conversation {
                request,
                events: &events,
                errors: Vec::new(),
                failed: false,
            };
            assert_eq!(
                fake_turn(
                    &mut data,
                    &[
                        (PROMPT_ECHO_OFF, c"Password:"),
                        (PROMPT_ECHO_OFF, c"One-time code:"),
                    ],
                ),
                Err(PamReturnCode::CONV_ERR),
            );
            assert!(data.stopped());
        });
        expect_prompt(&receive, 3, "One-time code:", false);
        drop(reply);
        worker.join().unwrap();
    }

    #[test]
    fn embedded_nul_answer_fails_without_handing_a_truncated_secret_to_pam() {
        let (request, _reply) = AuthRequest::new(4, secret("prefix\0suffix"));
        let (events, _receive) = async_channel::unbounded();
        let mut data = Conversation {
            request,
            events: &events,
            errors: Vec::new(),
            failed: false,
        };
        assert_eq!(
            fake_turn(&mut data, &[(PROMPT_ECHO_OFF, c"Password:")]),
            Err(PamReturnCode::CONV_ERR),
        );
        assert!(data.failed);
    }
}
