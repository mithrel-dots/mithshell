use super::*;
use serde_json::{Value, json};

fn event(seq: u64, fields: Value) -> WireEvent {
    decode_event(&line(seq, fields)).unwrap()
}

fn line(seq: u64, fields: Value) -> String {
    let mut base = json!({
        "type": "state", "schema_version": 1, "epoch_id": "daemon/opaque",
        "seq": seq, "observed_at": "2026-10-22T12:00:00Z", "listening": false,
        "recording_note": false, "active_note_session_id": "", "text": "", "final": false
    });
    base.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    format!("{base}\n")
}

fn state() -> VoiceState {
    VoiceState {
        connected: true,
        awaiting_snapshot: true,
        ..Default::default()
    }
}

#[test]
fn thousands_of_ambient_events_and_renewals_keep_bounded_revision_metadata() {
    let mut s = state();
    for seq in 0..4000 {
        apply(
            &mut s,
            event(
                seq,
                json!({
                    "type": "transcript", "utterance_id": format!("ambient/{seq}"),
                    "revision": 2, "final": true, "text": "not displayed",
                    "stream_id": "stream", "capture_epoch_id": format!("clock/{}", seq / 20)
                }),
            ),
        );
        assert!(s.transcripts.len() <= MAX_HISTORY);
        assert!(s.outcomes.is_empty());
        assert!(s.text.is_empty());
        assert!(!s.shown());
    }
    assert!(!s.transcripts.contains_key("ambient/0"));
    apply(
        &mut s,
        event(
            4000,
            json!({
                "type": "transcript", "utterance_id": "ambient/3999", "revision": 3,
                "recording_note": true, "active_note_session_id": "new", "text": "too late",
                "stream_id": "stream", "capture_epoch_id": "renewed"
            }),
        ),
    );
    assert!(
        s.text.is_empty(),
        "recent final tombstone must reject revisions"
    );
}

#[test]
fn long_recording_and_delayed_outcomes_preserve_pinned_identity_and_display() {
    let mut s = state();
    apply(
        &mut s,
        event(
            0,
            json!({
                "type": "transcript", "utterance_id": "waiting/u", "revision": 2,
                "note_session_id": "waiting", "recording_note": true,
                "active_note_session_id": "waiting", "text": "waiting text", "stream_id": "s"
            }),
        ),
    );
    for seq in 1..4000 {
        apply(
            &mut s,
            event(
                seq,
                json!({
                    "type": "transcript", "utterance_id": format!("active/{seq}"), "revision": 2,
                    "note_session_id": "active", "recording_note": true,
                    "active_note_session_id": "active", "text": "current caption", "stream_id": "s",
                    "capture_epoch_id": format!("clock/{}", seq / 10)
                }),
            ),
        );
        assert!(s.transcripts.len() <= MAX_HISTORY);
    }
    assert!(s.transcripts.contains_key("waiting/u"));
    for seq in 4000..7000 {
        apply(
            &mut s,
            event(
                seq,
                json!({
                    "type": "note.saved", "note_session_id": format!("settled/{seq}"),
                    "text": "saved", "stream_id": "s", "capture_epoch_id": "renewed",
                    "recording_note": true, "active_note_session_id": "active"
                }),
            ),
        );
        assert!(s.outcomes.len() <= MAX_HISTORY);
        assert_eq!(s.pending.len(), 2);
    }
    assert!(!s.outcomes.contains_key("settled/4000"));
    apply(
        &mut s,
        event(
            7000,
            json!({
                "type": "conversation.response", "note_session_id": "waiting", "action": "search",
                "text": "delayed results", "stream_id": "s", "capture_epoch_id": "renewed",
                "recording_note": true, "active_note_session_id": "active"
            }),
        ),
    );
    assert_eq!(s.displayed_session, "waiting");
    assert_eq!(s.text, "delayed results");
    assert_eq!(s.status(), "Search results");
    assert!(s.shown());
    assert!(s.pending.contains("active"));
    assert!(!s.pending.contains("waiting"));
    // Idle ambient traffic cannot evict the displayed outcome or the latest
    // revision of the unresolved session, even over many capture renewals.
    for seq in 7001..10000 {
        apply(
            &mut s,
            event(
                seq,
                json!({
                    "type": "transcript", "utterance_id": format!("ambient/{seq}"), "revision": 1,
                    "text": "ambient", "stream_id": "s", "capture_epoch_id": format!("c/{seq}")
                }),
            ),
        );
    }
    assert_eq!(s.text, "delayed results");
    assert_eq!(s.status(), "Search results");
    assert!(s.transcripts.contains_key("active/3999"));
    assert_eq!(s.transcripts.len(), MAX_HISTORY);
    assert_eq!(s.outcomes.len(), MAX_HISTORY);
    apply(
        &mut s,
        event(
            10000,
            json!({"type": "level", "level": 0.5, "stream_id": "s"}),
        ),
    );
    assert_eq!(s.level, 0.5);
    assert_eq!(s.transcripts.len(), MAX_HISTORY);
    assert_eq!(s.outcomes.len(), MAX_HISTORY);
    assert!(s.transcripts.contains_key("active/3999"));
    assert!(s.outcomes.contains_key("waiting"));
    apply(
        &mut s,
        event(
            10001,
            json!({
                "type": "transcript", "utterance_id": "active/3999", "revision": 1,
                "note_session_id": "active", "text": "stale", "stream_id": "s"
            }),
        ),
    );
    assert_eq!(s.text, "delayed results");
    apply(
        &mut s,
        event(
            10002,
            json!({
                "type": "transcript", "utterance_id": "late/waiting", "revision": 1,
                "note_session_id": "waiting", "text": "late caption", "stream_id": "s"
            }),
        ),
    );
    assert_eq!(s.text, "delayed results");
}

#[test]
fn adversarial_pending_growth_fails_visibly_until_a_new_snapshot() {
    let mut s = state();
    for seq in 0..4000 {
        apply(
            &mut s,
            event(
                seq,
                json!({
                    "recording_note": true, "active_note_session_id": format!("session/{seq}"),
                    "capture_epoch_id": format!("clock/{seq}")
                }),
            ),
        );
        assert!(s.pending.len() <= MAX_PENDING);
    }
    assert!(s.history_overflow);
    assert_eq!(s.pending.len(), MAX_PENDING);
    assert_eq!(s.active_session, format!("session/{}", MAX_PENDING - 1));
    assert_eq!(s.status(), "Capture failed");
    assert!(s.capture_error.as_deref().unwrap().contains("reconnect"));
    assert!(s.shown());
    s.awaiting_snapshot = true;
    apply(
        &mut s,
        event(
            4000,
            json!({
                "recording_note": true, "active_note_session_id": "recovered"
            }),
        ),
    );
    assert!(!s.history_overflow);
    assert_eq!(s.pending.len(), 1);
    assert_eq!(s.active_session, "recovered");
    assert!(s.capture_error.is_none());
    assert!(s.active());
}

#[tokio::test]
async fn socket_frames_are_bounded_and_subscription_sends_no_bytes() {
    use std::io::{Cursor, ErrorKind};
    use tokio::io::AsyncWriteExt;

    let line = concat!(
        "{\"type\":\"state\",\"schema_version\":1,\"epoch_id\":\"e\",\"seq\":0,",
        "\"observed_at\":\"2026-10-22T12:00:00Z\",\"listening\":false,",
        "\"recording_note\":false,\"active_note_session_id\":\"\",\"text\":\"\",\"final\":false}\n"
    );
    let (client, mut server) = UnixStream::pair().unwrap();
    server.write_all(line.as_bytes()).await.unwrap();
    server.write_all(line.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    assert_eq!(read_event(&mut reader).await.unwrap().kind, "state");
    assert_eq!(read_event(&mut reader).await.unwrap().seq, 0);
    // WouldBlock, rather than EOF, also verifies there was no write-half close.
    assert_eq!(
        server.try_read(&mut [0; 1]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(read_event(&mut Cursor::new(line.trim_end())).await.is_err());
    assert!(
        read_event(&mut Cursor::new(vec![b' '; MAX_MESSAGE_BYTES as usize + 1]))
            .await
            .is_err()
    );
    assert!(read_event(&mut Cursor::new(b"\xff\n")).await.is_err());
}

#[test]
fn live_ambient_revisions_display_without_session_attribution() {
    let mut s = state();
    for (seq, revision, text) in [(0, 1, "live"), (1, 2, "live words"), (2, 1, "stale")] {
        apply(
            &mut s,
            event(
                seq,
                json!({"type": "transcript", "utterance_id": "ambient",
            "revision": revision, "text": text, "recording_note": true,
            "active_note_session_id": "selected"}),
            ),
        );
    }
    assert_eq!(s.text, "live words");
    assert!(s.displayed_session.is_empty());
    assert!(s.transcripts["ambient"].session.is_empty());
    assert!(s.shown());
}

#[tokio::test(start_paused = true)]
async fn error_lingers_once_and_expiry_keeps_a_partial_frame() {
    use tokio::io::AsyncWriteExt;

    let (client, mut daemon) = UnixStream::pair().unwrap();
    let state = SharedState::default();
    let worker = state.clone();
    let (changed, rx) = async_channel::bounded(1);
    let task = tokio::spawn(async move { observe(client, &worker, &changed).await });
    daemon
        .write_all(
            line(
                0,
                json!({"capture_state":"error","capture_error":"synthetic failure"}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    rx.recv().await.unwrap();
    {
        let s = state.lock().unwrap();
        assert_eq!(
            (s.status(), s.body(), s.shown()),
            ("Capture failed", "synthetic failure", true)
        );
    }
    let recovery = line(
        1,
        json!({"recording_note":true,"active_note_session_id":"new"}),
    );
    daemon.write_all(&recovery.as_bytes()[..20]).await.unwrap();
    // The task is still reading those same bytes when its one linger timer fires.
    rx.recv().await.unwrap();
    assert!(!state.lock().unwrap().shown());
    daemon.write_all(&recovery.as_bytes()[20..]).await.unwrap();
    rx.recv().await.unwrap();
    assert_eq!(state.lock().unwrap().status(), "Listening");
    drop(daemon);
    task.await.unwrap();
}

#[tokio::test]
async fn private_subscription_reconnects_without_writing_files_and_closes_an_idle_peer() {
    use std::{fs, os::unix::fs::DirBuilderExt, time::SystemTime};
    use tokio::{io::AsyncWriteExt, net::UnixListener, time::timeout};

    let dir = env::temp_dir().join(format!(
        "voice-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let path = dir.join("voice.sock");
    let note = dir.join("existing-note");
    fs::write(&note, b"keep this file").unwrap();
    std::os::unix::fs::symlink(&note, &path).unwrap();
    let state = SharedState::default();
    let (changes, _rx) = async_channel::bounded(1);
    // A misconfigured endpoint is only ever connected to, never opened as a file.
    assert!(
        timeout(Duration::from_millis(20), listen(&path, &state, &changes))
            .await
            .is_err()
    );
    assert_eq!(fs::read_link(&path).unwrap(), note);
    fs::remove_file(&path).unwrap();

    let socket = UnixListener::bind(&path).unwrap();
    let (state, changes) = subscribe(path.clone());
    timeout(Duration::from_secs(6), async {
        let (mut peer, _) = socket.accept().await.unwrap();
        peer.write_all(line(1, json!({"type":"error", "error":"not a snapshot"})).as_bytes())
            .await
            .unwrap();
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
        assert!(!state.lock().unwrap().shown());
        let (mut peer, _) = socket.accept().await.unwrap();
        peer.write_all(line(0, json!({})).as_bytes()).await.unwrap();
        peer.write_all(
            line(
                1,
                json!({"type":"note.saved","note_session_id":"private",
            "note_id":note, "text":"synthetic acknowledgment"}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        loop {
            changes.recv().await.unwrap();
            if state.lock().unwrap().shown() {
                break;
            }
        }
        {
            let s = state.lock().unwrap();
            assert_eq!(
                (s.status(), s.body()),
                ("Note saved", "synthetic acknowledgment")
            );
        }
        drop(changes);
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    })
    .await
    .unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"keep this file");
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        2,
        "no transcript or result persisted"
    );
    fs::remove_file(path).unwrap();
    fs::remove_file(note).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn canceled_capture_hides_pending_work_and_responses_without_lingering() {
    let mut s = state();
    apply(
        &mut s,
        event(
            0,
            json!({"recording_note": true, "active_note_session_id": "pending"}),
        ),
    );
    apply(
        &mut s,
        event(
            1,
            json!({"type": "conversation.response", "action": "clarify",
        "note_session_id": "old", "text": "Which note?"}),
        ),
    );
    assert!(s.shown());
    apply(&mut s, event(2, json!({"capture_state": "canceled"})));
    assert!(!s.active());
    assert!(s.linger_until.is_none());
    assert!(!s.shown());
    apply(
        &mut s,
        event(
            3,
            json!({"capture_state": "canceled", "type": "level", "level": 0.0}),
        ),
    );
    assert!(!s.shown());
    apply(
        &mut s,
        event(
            4,
            json!({"capture_state": "streaming", "recording_note": true,
        "active_note_session_id": "next"}),
        ),
    );
    assert!(s.shown());
}

#[test]
fn revisions_replace_and_delayed_results_keep_their_session() {
    let mut s = state();
    apply(&mut s, event(0, json!({})));
    for (seq, revision, text, final_text) in [
        (1, 1, "first", false),
        (2, 2, "replacement", false),
        (3, 1, "stale", false),
        (4, 3, "final", true),
        (5, 4, "too late", true),
    ] {
        apply(
            &mut s,
            event(
                seq,
                json!({"type": "transcript", "utterance_id": "opaque/u",
            "revision": revision, "text": text, "final": final_text, "note_session_id": "old"}),
            ),
        );
    }
    assert_eq!(s.text, "final");
    assert_eq!(s.transcripts.len(), 1);
    apply(
        &mut s,
        event(
            6,
            json!({"recording_note": true, "active_note_session_id": "new"}),
        ),
    );
    apply(
        &mut s,
        event(
            7,
            json!({"type": "note.saved", "note_session_id": "old", "note_id": "n",
        "recording_note": true, "active_note_session_id": "new", "text": "Created it"}),
        ),
    );
    assert_eq!(s.displayed_session, "old");
    assert!(s.pending.contains("new"));
    assert!(!s.pending.contains("old"));
    assert!(s.details.contains("Note: n"));
    assert_eq!(s.status(), "Note saved");
    apply(
        &mut s,
        event(
            8,
            json!({"type": "transcript", "utterance_id": "ambient", "revision": 1,
        "text": "ambient speech", "recording_note": true, "active_note_session_id": "new"}),
        ),
    );
    assert_eq!(s.text, "ambient speech");
    assert!(s.displayed_session.is_empty());
    assert!(s.outcomes.contains_key("old"));
}

#[test]
fn renewal_preserves_conversation_and_resets_only_audio_meter() {
    let mut s = state();
    apply(
        &mut s,
        event(
            0,
            json!({"capture_state": "starting", "stream_id": "stream",
        "capture_epoch_id": "clock-a", "namespace": "work", "mode": "ai"}),
        ),
    );
    assert!(s.active());
    assert_eq!(s.status(), "Initializing microphone");
    apply(
        &mut s,
        event(
            1,
            json!({"capture_state": "streaming", "stream_id": "stream",
        "capture_epoch_id": "clock-a", "listening": true, "recording_note": true,
        "active_note_session_id": "session"}),
        ),
    );
    apply(
        &mut s,
        event(
            2,
            json!({"type": "transcript", "utterance_id": "u", "revision": 1,
        "text": "question", "note_session_id": "session", "capture_state": "streaming",
        "stream_id": "stream", "capture_epoch_id": "clock-a", "audio_start_ms": 10000}),
        ),
    );
    apply(
        &mut s,
        event(
            3,
            json!({"capture_state": "renewing", "stream_id": "stream",
        "capture_epoch_id": "clock-a"}),
        ),
    );
    assert!(s.connected);
    assert_eq!(s.status(), "Renewing microphone");
    assert!(s.pending.contains("session"));
    s.level = 0.8;
    apply(
        &mut s,
        event(
            4,
            json!({"capture_state": "streaming", "listening": true,
        "stream_id": "stream", "capture_epoch_id": "clock-b"}),
        ),
    );
    assert_eq!(s.level, 0.0);
    assert_eq!(s.text, "question");
    assert_eq!(s.transcripts.len(), 1);
    apply(
        &mut s,
        event(
            5,
            json!({"type": "transcript", "utterance_id": "u2", "revision": 1,
        "text": "after renewal", "note_session_id": "session", "capture_state": "streaming",
        "stream_id": "stream", "capture_epoch_id": "clock-b", "audio_start_ms": 0}),
        ),
    );
    assert_eq!(s.text, "after renewal");
    assert_eq!(s.transcripts.len(), 2);
}

#[test]
fn conversational_outcomes_are_not_transcripts() {
    let mut s = state();
    apply(&mut s, event(0, json!({})));
    for (i, action, label) in [
        (1, "search", "Search results"),
        (2, "clarify", "Clarification needed"),
        (3, "summarize", "Summary"),
        (4, "read", "Note contents"),
        (5, "cancel", "Canceled"),
    ] {
        apply(
            &mut s,
            event(
                i,
                json!({"type": "conversation.response", "note_session_id": "s",
            "text": "Response or question", "action": action, "note_ids": ["z", "a"]}),
            ),
        );
        assert_eq!(s.status(), label);
        assert_eq!(s.active(), action != "cancel");
        assert!(s.transcripts.is_empty());
        assert!(s.details.contains("1. z\n2. a"));
    }
}

#[test]
fn writes_preserve_acknowledgment_and_processing_metadata() {
    let mut s = state();
    for (i, action, label) in [
        (0, "create", "Note saved"),
        (1, "append", "Appended to note"),
    ] {
        apply(
            &mut s,
            event(
                i,
                json!({"type": "note.saved", "note_session_id": "s", "note_id": "n",
            "action": action, "text": "Done", "processing": "raw_fallback",
            "fallback_reason": "unavailable", "image_status": "retained"}),
            ),
        );
        assert_eq!(s.status(), label);
        assert_eq!(s.text, "Done");
        assert!(s.details.contains("raw_fallback\nunavailable\nretained"));
        assert!(s.transcripts.is_empty());
    }
}

#[test]
fn reconnect_snapshot_replaces_state_even_at_same_sequence() {
    let mut s = state();
    apply(
        &mut s,
        event(
            10,
            json!({"capture_state": "streaming", "stream_id": "old",
        "recording_note": true, "active_note_session_id": "lost"}),
        ),
    );
    s.text = "stale partial".into();
    s.awaiting_snapshot = true;
    apply(
        &mut s,
        event(10, json!({"capture_state": "renewing", "stream_id": "old"})),
    );
    assert!(s.pending.is_empty());
    assert!(!s.recording);
    assert!(s.text.is_empty());
    assert_eq!(s.status(), "Renewing microphone");
    apply(&mut s, event(9, json!({"capture_state": "error"})));
    assert_eq!(s.status(), "Renewing microphone");
    apply(
        &mut s,
        event(
            0,
            json!({"epoch_id": "new daemon", "capture_state": "starting"}),
        ),
    );
    assert_eq!(s.seq, Some(0));
    assert_eq!(s.status(), "Initializing microphone");
    apply(
        &mut s,
        event(
            1,
            json!({"epoch_id": "new daemon", "type": "transcript",
        "utterance_id": "reused", "revision": 1, "note_session_id": "s", "text": "fresh"}),
        ),
    );
    assert_eq!(s.text, "fresh");
}

#[test]
fn stream_change_resets_local_identity_but_new_outcomes_still_arrive() {
    let mut s = state();
    apply(
        &mut s,
        event(
            0,
            json!({"stream_id": "one", "recording_note": true,
        "active_note_session_id": "old"}),
        ),
    );
    apply(
        &mut s,
        event(1, json!({"stream_id": "two", "capture_state": "starting"})),
    );
    assert!(s.pending.is_empty());
    apply(
        &mut s,
        event(
            2,
            json!({"stream_id": "two", "type": "note.saved",
        "note_session_id": "old", "note_id": "n"}),
        ),
    );
    assert_eq!(s.displayed_session, "old");
    assert_eq!(s.outcome, Outcome::Saved);
}

#[test]
fn legacy_optional_fields_and_additive_events() {
    let mut s = state();
    apply(&mut s, event(0, json!({})));
    assert_eq!(s.status(), "Idle");
    apply(
        &mut s,
        event(
            1,
            json!({"type": "future.event", "future": {"anything": null}, "listening": true}),
        ),
    );
    assert_eq!(s.status(), "Listening");
    apply(
        &mut s,
        event(
            2,
            json!({"type": "conversation.response", "note_session_id": "s", "text": "Legacy response"}),
        ),
    );
    assert_eq!(s.status(), "Response");
    apply(
        &mut s,
        event(
            3,
            json!({"type": "note.saved", "note_session_id": "s", "note_id": "n"}),
        ),
    );
    assert_eq!(s.status(), "Note saved");
    let base = json!({"type":"state", "schema_version":1, "epoch_id":"e", "seq":0,
        "observed_at":"2026-10-22T12:00:00Z", "listening":false, "recording_note":false,
        "active_note_session_id":"", "text":"", "final":false});
    let mut invalid = base.clone();
    invalid["capture_state"] = Value::Null;
    assert!(decode_event(&invalid.to_string()).is_err());
    invalid = base;
    invalid.as_object_mut().unwrap().remove("listening");
    assert!(decode_event(&invalid.to_string()).is_err());
}

#[test]
fn errors_and_cancellation_are_attributed_without_clearing_other_work() {
    let mut s = state();
    apply(
        &mut s,
        event(
            0,
            json!({"recording_note": true, "active_note_session_id": "new"}),
        ),
    );
    for (i, kind, expected) in [
        (1, "note.error", Outcome::Failed),
        (2, "note.canceled", Outcome::Canceled),
        (3, "error", Outcome::Failed),
    ] {
        apply(
            &mut s,
            event(
                i,
                json!({"type": kind, "note_session_id": "old", "error": "problem"}),
            ),
        );
        assert_eq!(s.outcome, expected);
        assert_eq!(s.displayed_session, "old");
        assert!(s.pending.contains("new"));
    }
    apply(
        &mut s,
        event(
            4,
            json!({"capture_state": "error", "capture_error": "Microphone unavailable"}),
        ),
    );
    assert_eq!(s.status(), "Capture failed");
    assert!(!s.active());
}

#[test]
fn retained_capture_error_does_not_keep_bubble_active() {
    let mut s = state();
    apply(
        &mut s,
        event(
            0,
            json!({"recording_note": true, "active_note_session_id": "pending"}),
        ),
    );
    apply(
        &mut s,
        event(
            1,
            json!({"type": "conversation.response", "action": "clarify",
        "note_session_id": "old", "text": "Which note?"}),
        ),
    );
    apply(
        &mut s,
        event(
            2,
            json!({"capture_state": "error", "capture_error": "Helper failed"}),
        ),
    );
    assert!(!s.active());
    assert!(s.linger_until.is_some());
    assert!(s.shown());
    s.linger_until = None;
    assert!(!s.shown());
    apply(
        &mut s,
        event(
            3,
            json!({"capture_state": "error", "capture_error": "Helper failed"}),
        ),
    );
    assert!(!s.shown());
}

#[test]
fn stale_acknowledgment_cannot_restart_the_linger() {
    let mut s = state();
    apply(
        &mut s,
        event(10, json!({"type":"note.saved", "text":"first"})),
    );
    assert!(s.shown());
    s.linger_until = None;
    apply(
        &mut s,
        event(10, json!({"type":"note.saved", "text":"stale"})),
    );
    assert!(!s.shown());
    assert_eq!(s.body(), "first");
}

#[test]
fn voice_motion_uses_the_selected_profile_and_cli_disable() {
    let mut config: AppConfig = toml::from_str(
        r#"
        [shell.motion]
        duration_scale = 2.0
        [shell.motion.peek_enter]
        duration_ms = 41
        [shell.motion.peek_exit]
        duration_ms = 42
        [shell.motion.island_fade_in]
        duration_ms = 51
        [shell.motion.island_fade_out]
        duration_ms = 52
    "#,
    )
    .unwrap();
    for (animation, (enter, exit)) in [
        (VoiceAnimation::Slide, (82, 84)),
        (VoiceAnimation::Fade, (102, 104)),
    ] {
        config.voice.animation = animation;
        let (a, b) = profiles(&config, true);
        assert_eq!(
            (a.duration.as_millis(), b.duration.as_millis()),
            (enter, exit)
        );
        let (a, b) = profiles(&config, false);
        assert!(a.duration.is_zero() && b.duration.is_zero());
    }
}

#[test]
fn the_meter_moves_alike_at_every_frame_rate_and_starts_at_the_pushed_peak() {
    let after = |frames: u32, rate: f64| {
        let mut s = VoiceState {
            recording: true,
            level: 1.,
            // Idle since long before the peak.
            phase: -10.,
            ..Default::default()
        };
        s.tick(0.);
        for frame in 1..=frames {
            s.tick(f64::from(frame) / rate);
        }
        (s.display_level, s.level)
    };
    let (display, level) = after(6, 60.);
    assert!(display > 0.5 && level > 0.5);
    // High rates included: Rune polls more than once per frame.
    for rate in [120., 240., 60_000.] {
        let (other, decayed) = after((rate / 10.) as u32, rate);
        assert!((other - display).abs() < 0.08, "{rate}: {other} {display}");
        assert!((decayed - level).abs() < 0.001);
    }
}
