//! Read-only Ginkgo voice feedback shared by the shell frontends.
//!
//! Subscribes to ginkgo's read-only NDJSON voice event socket
//! (`$XDG_RUNTIME_DIR/ginkgo-voice.sock`) and shows a bubble in a screen
//! corner for capture transitions, selected notes, and conversational outcomes.

use std::{
    collections::{HashMap, HashSet},
    env,
    f64::consts::TAU,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use async_channel::{Receiver, Sender};
use log::debug;
use serde::Deserialize;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader},
    net::UnixStream,
};

use crate::{
    config::{AppConfig, VoiceAnimation},
    motion::{Profile, Transition},
};

const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(16);
const MAX_MESSAGE_BYTES: u64 = 65_536;
// Bounded tombstone windows, not a conversation archive. Old identities may be
// accepted again after eviction; delayed outcomes always carry their own session.
const MAX_HISTORY: usize = 512;
const MAX_PENDING: usize = 128;
pub(crate) const ORB_SIZE: i32 = 124;
/// Must match `.voice-surface { margin }`, which leaves room for its shadow.
pub(crate) const SHADOW_SPACE: i32 = 24;
const LINGER: Duration = Duration::from_millis(1500);

pub(crate) fn profiles(config: &AppConfig, animations: bool) -> (Profile, Profile) {
    let (enter, exit) = match config.voice.animation {
        VoiceAnimation::Fade => (Transition::IslandFadeIn, Transition::IslandFadeOut),
        VoiceAnimation::Slide => (Transition::PeekEnter, Transition::PeekExit),
    };
    let resolve =
        |t: Transition| t.resolve(config.shell.motion, animations, config.shell.animation_ms);
    (resolve(enter), resolve(exit))
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    recording_note: bool,
    active_note_session_id: String,
    schema_version: u32,
    epoch_id: String,
    seq: u64,
    observed_at: String,
    listening: bool,
    #[serde(rename = "final")]
    final_text: bool,
    #[serde(default)]
    note_session_id: String,
    text: String,
    #[serde(default)]
    level: Option<f64>,
    #[serde(default)]
    error: Option<String>,
    capture_state: Option<String>,
    stream_id: Option<String>,
    capture_epoch_id: Option<String>,
    namespace: Option<String>,
    mode: Option<String>,
    capture_error: Option<String>,
    utterance_id: Option<String>,
    revision: Option<u64>,
    action: Option<String>,
    note_id: Option<String>,
    note_ids: Option<Vec<String>>,
    processing: Option<String>,
    fallback_reason: Option<String>,
    image_status: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Outcome {
    #[default]
    None,
    Saved,
    Appended,
    Response,
    Clarify,
    Canceled,
    Failed,
}

#[derive(Debug)]
struct Revision {
    revision: u64,
    final_text: bool,
    session: String,
    seq: u64,
}

#[derive(Debug)]
struct Settled {
    action: Option<String>,
    seq: u64,
}

#[derive(Debug, Default)]
pub(crate) struct VoiceState {
    pub(crate) connected: bool,
    awaiting_snapshot: bool,
    epoch_id: String,
    seq: Option<u64>,
    listening: bool,
    pub(crate) capture_state: String,
    stream_id: Option<String>,
    capture_epoch_id: Option<String>,
    namespace: Option<String>,
    mode: Option<String>,
    pub(crate) capture_error: Option<String>,
    active_session: String,
    /// Revisions are keyed by opaque utterance identity, never audio offsets.
    transcripts: HashMap<String, Revision>,
    outcomes: HashMap<String, Settled>,
    displayed_utterance: String,
    history_overflow: bool,
    displayed_session: String,
    details: String,
    pub(crate) recording: bool,
    pub(crate) level: f64,
    /// Smoothed level used for drawing.
    pub(crate) display_level: f64,
    /// Seconds, for the processing spinner.
    pub(crate) phase: f64,
    pub(crate) text: String,
    outcome: Outcome,
    /// Note sessions armed by the trigger word that have not yet been saved,
    /// canceled, or failed. The bubble is only shown while one is in flight.
    pending: HashSet<String>,
    /// Keeps the bubble up briefly after the last session settles.
    linger_until: Option<Instant>,
}

impl VoiceState {
    fn protected_session(&self, session: &str) -> bool {
        !session.is_empty()
            && (session == self.active_session
                || session == self.displayed_session
                || self.pending.contains(session))
    }

    fn trim_history(&mut self) {
        if self.transcripts.len() > MAX_HISTORY {
            self.trim_transcripts();
        }
        while self.outcomes.len() > MAX_HISTORY {
            let victim = self
                .outcomes
                .iter()
                .filter(|(session, _)| !self.protected_session(session))
                .min_by_key(|(_, outcome)| outcome.seq)
                .map(|(session, _)| session.clone())
                .expect("history capacity exceeds protected session count");
            self.outcomes.remove(&victim);
        }
    }

    fn trim_transcripts(&mut self) {
        // Pin only the newest revision identity per unresolved/displayed session,
        // not every utterance ever spoken in a single long recording. Including
        // the displayed ambient caption, at most MAX_PENDING + 3 entries are pinned.
        let mut latest = HashMap::new();
        for (id, revision) in &self.transcripts {
            if self.protected_session(&revision.session) {
                let entry = latest
                    .entry(&revision.session)
                    .or_insert((id, revision.seq));
                if revision.seq > entry.1 {
                    *entry = (id, revision.seq);
                }
            }
        }
        let pinned: HashSet<_> = latest.values().map(|(id, _)| (*id).clone()).collect();
        while self.transcripts.len() > MAX_HISTORY {
            let victim = self
                .transcripts
                .iter()
                .filter(|(id, _)| **id != self.displayed_utterance && !pinned.contains(*id))
                .min_by_key(|(_, revision)| revision.seq)
                .map(|(id, _)| id.clone())
                .expect("history capacity exceeds pinned revision count");
            self.transcripts.remove(&victim);
        }
    }

    fn dismissed(&self) -> bool {
        self.capture_state == "canceled"
            || (self.outcome == Outcome::Canceled && !self.recording && self.pending.is_empty())
    }

    pub(crate) fn shown(&self) -> bool {
        self.connected && !self.dismissed() && (self.active() || self.linger_until.is_some())
    }

    pub(crate) fn body(&self) -> &str {
        self.capture_error.as_deref().unwrap_or(&self.text)
    }

    pub(crate) fn spinning(&self) -> bool {
        !self.recording && !self.pending.is_empty()
    }

    pub(crate) fn tick(&mut self, seconds: f64) {
        // A 60 Hz frame's worth of motion, or less when called more often.
        let frames = ((seconds - self.phase) * 60.).clamp(0., 1.);
        self.phase = seconds;
        let target = if self.recording {
            self.level
        } else if self.spinning() {
            0.3 + 0.2 * (seconds * TAU * 0.8).sin()
        } else {
            0.0
        };
        self.display_level += (target - self.display_level) * (1. - 0.75_f64.powf(frames));
        self.level *= 0.92_f64.powf(frames);
    }

    fn active(&self) -> bool {
        self.connected
            && !self.dismissed()
            && self.capture_state != "error"
            && (self.recording
                || !self.pending.is_empty()
                || matches!(
                    self.capture_state.as_str(),
                    "starting" | "renewing" | "stopping"
                )
                || matches!(self.outcome, Outcome::Response | Outcome::Clarify))
    }

    pub(crate) fn phase_class(&self) -> &'static str {
        match self.outcome {
            Outcome::Failed => "failed",
            _ if self.capture_state == "error" => "failed",
            Outcome::Clarify | Outcome::Response => "processing",
            _ if matches!(
                self.capture_state.as_str(),
                "starting" | "renewing" | "stopping"
            ) =>
            {
                "processing"
            }
            _ if self.recording => "recording",
            _ if !self.pending.is_empty() => "processing",
            Outcome::Canceled => "canceled",
            _ => "saved",
        }
    }

    pub(crate) fn status(&self) -> &'static str {
        match self.outcome {
            _ if !self.connected => "Disconnected",
            _ if self.capture_state == "error" => "Capture failed",
            _ if self.capture_state == "starting" => "Initializing microphone",
            _ if self.capture_state == "renewing" => "Renewing microphone",
            _ if self.capture_state == "stopping" => "Stopping microphone",
            Outcome::Clarify => "Clarification needed",
            Outcome::Response => match self
                .outcomes
                .get(&self.displayed_session)
                .and_then(|e| e.action.as_deref())
            {
                Some("search") => "Search results",
                Some("read") => "Note contents",
                Some("summarize") => "Summary",
                Some("cancel") => "Canceled",
                _ => "Response",
            },
            Outcome::Failed => "Failed",
            Outcome::Appended => "Appended to note",
            Outcome::Saved => "Note saved",
            Outcome::Canceled => "Canceled",
            _ if self.recording => "Listening",
            _ if !self.pending.is_empty() => "Processing",
            _ if self.listening => "Listening",
            _ if self.capture_state == "canceled" => "Canceled",
            _ => "Idle",
        }
    }
}

pub(crate) fn socket_path() -> PathBuf {
    if let Some(path) = env::var_os("GINKGO_VOICE_SOCKET").filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("ginkgo-voice.sock");
    }
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".local/share/ginkgo/ipc-voice.sock")
}

pub(crate) type SharedState = Arc<Mutex<VoiceState>>;

/// One wakeup is enough: the state, including peak level and pending identities,
/// is reduced in wire order. Dropping the receiver cancels connect/read/backoff.
pub(crate) fn subscribe(path: PathBuf) -> (SharedState, Receiver<()>) {
    let state = SharedState::default();
    let worker = state.clone();
    let (changed, receiver) = async_channel::bounded(1);
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(rt) => rt.block_on(async {
                tokio::select! {
                    biased;
                    _ = changed.closed() => {}
                    _ = listen(&path, &worker, &changed) => {}
                }
            }),
            Err(error) => log::warn!("cannot start Ginkgo voice listener: {error}"),
        }
    });
    (state, receiver)
}

async fn listen(path: &Path, state: &SharedState, changed: &Sender<()>) {
    let mut retry = RETRY_DELAY;
    loop {
        match UnixStream::connect(path).await {
            Ok(stream) => {
                let started = Instant::now();
                observe(stream, state, changed).await;
                *state.lock().unwrap() = VoiceState::default();
                let _ = changed.try_send(());
                if started.elapsed() >= MAX_RETRY_DELAY {
                    retry = RETRY_DELAY;
                }
            }
            Err(error) => debug!("ginkgo voice socket unavailable: {error}"),
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(MAX_RETRY_DELAY);
    }
}

async fn observe(stream: UnixStream, state: &SharedState, changed: &Sender<()>) {
    let mut reader = BufReader::new(stream);
    let Ok(mut event) = read_event(&mut reader).await else {
        return;
    };
    if event.kind != "state" {
        return;
    }
    *state.lock().unwrap() = VoiceState {
        connected: true,
        awaiting_snapshot: true,
        ..Default::default()
    };
    loop {
        let deadline = {
            let mut s = state.lock().unwrap();
            apply(&mut s, event);
            s.linger_until
        };
        let _ = changed.try_send(());
        let mut read = std::pin::pin!(read_event(&mut reader));
        let next = if let Some(until) = deadline {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(until.into()) => {
                    state.lock().unwrap().linger_until = None;
                    let _ = changed.try_send(());
                    // Keep any partial NDJSON frame read before expiry.
                    read.await
                }
                event = &mut read => event,
            }
        } else {
            read.await
        };
        match next {
            Ok(next) => event = next,
            Err(_) => return,
        }
    }
}

async fn read_event(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<WireEvent, String> {
    // Bound allocations, require a complete NDJSON frame. Never write or
    // half-close this read-only subscription.
    let mut line = String::new();
    reader
        .take(MAX_MESSAGE_BYTES)
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    if !line.ends_with('\n') {
        return Err("incomplete or oversized voice event".into());
    }
    decode_event(&line)
}

fn decode_event(line: &str) -> Result<WireEvent, String> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    // serde's Option accepts null, but the protocol only permits omission.
    for key in [
        "capture_state",
        "stream_id",
        "capture_epoch_id",
        "namespace",
        "mode",
        "capture_error",
        "utterance_id",
        "revision",
        "action",
        "note_id",
        "note_ids",
        "processing",
        "fallback_reason",
        "image_status",
        "level",
        "speech",
        "error",
        "note_session_id",
        "audio_start_ms",
        "audio_end_ms",
    ] {
        if value.get(key).is_some_and(|v| v.is_null()) {
            return Err("null optional field".into());
        }
    }
    for key in ["audio_start_ms", "audio_end_ms"] {
        if value.get(key).is_some_and(|v| v.as_u64().is_none()) {
            return Err("invalid audio offset".into());
        }
    }
    if value.get("speech").is_some_and(|v| !v.is_boolean()) {
        return Err("invalid speech activity".into());
    }
    let event: WireEvent = serde_json::from_value(value).map_err(|e| e.to_string())?;
    if event.schema_version != 1 || event.epoch_id.is_empty() || event.observed_at.is_empty() {
        return Err("invalid envelope".into());
    }
    if event.kind == "transcript"
        && (event.utterance_id.as_ref().is_none_or(String::is_empty)
            || event.revision.unwrap_or(0) == 0)
    {
        return Err("invalid transcript".into());
    }
    Ok(event)
}

fn apply(s: &mut VoiceState, event: WireEvent) {
    let snapshot = s.awaiting_snapshot;
    let epoch_changed = s.epoch_id != event.epoch_id;
    if !snapshot && !epoch_changed && s.seq.is_some_and(|seq| event.seq <= seq) {
        return;
    }
    let stream_changed = s.stream_id != event.stream_id;
    if snapshot || epoch_changed || stream_changed {
        // A snapshot has no history and cannot settle missed outcomes. Discard
        // stale pending work rather than leaving a spinner running forever.
        *s = VoiceState {
            connected: s.connected,
            ..VoiceState::default()
        };
    }
    if s.history_overflow {
        return;
    }
    let was_active = s.active();
    let was_failed = s.capture_state == "error";
    let outcome = matches!(
        event.kind.as_str(),
        "note.saved" | "note.canceled" | "note.error" | "error"
    );
    if !event.active_note_session_id.is_empty()
        && !s.pending.contains(&event.active_note_session_id)
        && s.pending.len() >= MAX_PENDING
    {
        // No finite cache can preserve arbitrarily many unresolved identities.
        // Fail visibly until a fresh snapshot/stream rather than dropping pending
        // work and pretending that the current conversation is still complete.
        s.history_overflow = true;
        s.recording = false;
        s.capture_state = "error".into();
        s.capture_error =
            Some("Too many unresolved voice sessions; reconnect voice service".into());
        s.linger_until = Some(Instant::now() + LINGER);
        return;
    }
    s.awaiting_snapshot = false;
    s.epoch_id = event.epoch_id.clone();
    s.seq = Some(event.seq);
    if s.capture_epoch_id != event.capture_epoch_id {
        // Only the audio meter resets on renewal; conversation identity survives.
        s.level = 0.0;
        s.display_level = 0.0;
    }
    s.capture_state = event.capture_state.clone().unwrap_or_default();
    s.capture_epoch_id = event.capture_epoch_id.clone();
    s.stream_id = event.stream_id.clone();
    s.namespace = event.namespace.clone();
    s.mode = event.mode.clone();
    s.capture_error = event.capture_error.clone();
    s.listening = event.listening;
    if event.recording_note && s.active_session != event.active_note_session_id {
        s.text.clear();
        s.details.clear();
        s.outcome = Outcome::None;
        s.displayed_session = event.active_note_session_id.clone();
        s.displayed_utterance.clear();
    }
    s.recording = event.recording_note;
    s.active_session = event.active_note_session_id.clone();
    if !event.active_note_session_id.is_empty() {
        s.pending.insert(event.active_note_session_id.clone());
    }
    match event.kind.as_str() {
        "level" => {
            if let Some(level) = event
                .level
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
            {
                s.level = s.level.max(level);
            }
        }
        "transcript" => transcript(s, event),
        "note.saved" | "conversation.response" | "note.canceled" | "note.error" => {
            s.pending.remove(&event.note_session_id);
            s.outcome = match event.kind.as_str() {
                "note.saved" if event.action.as_deref() == Some("append") => Outcome::Appended,
                "note.saved" => Outcome::Saved,
                "conversation.response" if event.action.as_deref() == Some("clarify") => {
                    Outcome::Clarify
                }
                "conversation.response" if event.action.as_deref() == Some("cancel") => {
                    Outcome::Canceled
                }
                "conversation.response" => Outcome::Response,
                "note.canceled" => Outcome::Canceled,
                _ => Outcome::Failed,
            };
            s.displayed_session = event.note_session_id.clone();
            s.displayed_utterance.clear();
            s.text = event.error.clone().unwrap_or_else(|| event.text.clone());
            let mut details = vec![format!("Session: {}", event.note_session_id)];
            if let Some(id) = &event.note_id {
                details.push(format!("Note: {id}"));
            }
            if let Some(ids) = &event.note_ids {
                details.extend(
                    ids.iter()
                        .enumerate()
                        .map(|(i, id)| format!("{}. {id}", i + 1)),
                );
            }
            for value in [
                &event.processing,
                &event.fallback_reason,
                &event.image_status,
            ]
            .into_iter()
            .flatten()
            {
                details.push(value.clone());
            }
            s.details = details.join("\n");
            s.outcomes.insert(
                event.note_session_id,
                Settled {
                    action: event.action,
                    seq: event.seq,
                },
            );
        }
        "error" => {
            s.pending.remove(&event.note_session_id);
            s.outcome = Outcome::Failed;
            s.text = event.error.unwrap_or_default();
            s.displayed_session = event.note_session_id;
            s.displayed_utterance.clear();
            s.details = if s.displayed_session.is_empty() {
                String::new()
            } else {
                format!("Session: {}", s.displayed_session)
            };
        }
        _ => {}
    }
    if s.active() || s.dismissed() {
        s.linger_until = None;
    } else if was_active || outcome || (!was_failed && s.capture_state == "error") {
        s.linger_until = Some(Instant::now() + LINGER);
    }
    s.trim_history();
}

fn transcript(s: &mut VoiceState, event: WireEvent) {
    let Some(id) = event.utterance_id else { return };
    let revision = event.revision.unwrap_or(0);
    if revision == 0
        || s.transcripts
            .get(&id)
            .is_some_and(|old| old.final_text || old.revision >= revision)
    {
        return;
    }
    // Ambient captions can be displayed but do not belong to the armed note.
    if (event.note_session_id.is_empty() && s.recording)
        || (!event.note_session_id.is_empty() && !s.outcomes.contains_key(&event.note_session_id))
    {
        s.outcome = Outcome::None;
        s.text = event.text;
        s.displayed_session.clone_from(&event.note_session_id);
        s.displayed_utterance.clone_from(&id);
        s.details = format!("Session: {}", event.note_session_id);
    }
    s.transcripts.insert(
        id,
        Revision {
            revision,
            final_text: event.final_text,
            session: event.note_session_id,
            seq: event.seq,
        },
    );
}

#[cfg(test)]
mod tests;
