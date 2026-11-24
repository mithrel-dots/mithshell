use std::{
    collections::{HashMap, VecDeque},
    env,
    ffi::OsString,
    os::unix::{fs::MetadataExt, io::AsRawFd},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_channel::{Receiver, Sender};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

mod transport;
use transport::{IO_TIMEOUT, Transport};

const CLIENT_ID: &str = "mithshell";
const RETRY_DELAY: Duration = Duration::from_secs(1);
const ENV_SOCKET_OVERRIDE: &str = "TARRAGON_UI_SOCKET";
const ENV_XDG_RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";

/// Resolves and caches the TarraGon UI socket path for the lifetime of the
/// process.
///
/// TarraGon's own daemon-side implementation resolves its listening path
/// with the exact same algorithm, so this must not drift from
/// [`resolve_ui_socket_path`] independently.
fn ui_socket_path() -> &'static Path {
    static SOCKET_PATH: OnceLock<PathBuf> = OnceLock::new();
    SOCKET_PATH.get_or_init(resolve_ui_socket_path)
}

/// Reads the environment once and delegates to the pure, testable
/// [`resolve_ui_socket_path_from`].
fn resolve_ui_socket_path() -> PathBuf {
    // SAFETY: `geteuid()` is a pure syscall with no invalid return value;
    // this mirrors the same call already made in `ipc::verify_peer_is_this_user`.
    let euid = unsafe { libc::geteuid() };
    resolve_ui_socket_path_from(
        env::var_os(ENV_SOCKET_OVERRIDE),
        env::var_os(ENV_XDG_RUNTIME_DIR),
        euid,
    )
}

/// The resolution order, in priority:
///
/// 1. `TARRAGON_UI_SOCKET`, used verbatim, when set and non-empty.
/// 2. `$XDG_RUNTIME_DIR/tarragon/ui.sock`, when `XDG_RUNTIME_DIR` is set and
///    non-empty.
/// 3. `/tmp/tarragon-{euid}/ui.sock`, the effective UID formatted as a
///    decimal string.
fn resolve_ui_socket_path_from(
    socket_override: Option<OsString>,
    xdg_runtime_dir: Option<OsString>,
    euid: u32,
) -> PathBuf {
    if let Some(path) = socket_override.filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(dir) = xdg_runtime_dir.filter(|value| !value.is_empty()) {
        return PathBuf::from(dir).join("tarragon").join("ui.sock");
    }
    PathBuf::from(format!("/tmp/tarragon-{euid}/ui.sock"))
}

async fn connect_verified(path: &Path) -> Result<tokio::net::UnixStream, String> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if path == resolve_ui_socket_path_from(None, None, uid) {
        validate_fallback_path(path, uid)?;
    }
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|error| error.to_string())?;
    verify_peer_uid(&stream, uid)?;
    Ok(stream)
}

fn validate_fallback_path(path: &Path, uid: u32) -> Result<(), String> {
    let parent = path.parent().ok_or("Socket has no parent directory")?;
    let directory = std::fs::symlink_metadata(parent).map_err(|error| error.to_string())?;
    let socket = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    use std::os::unix::fs::FileTypeExt;
    if !directory.is_dir() || directory.uid() != uid || directory.mode() & 0o022 != 0 {
        return Err("Unsafe TarraGon fallback directory".into());
    }
    if !socket.file_type().is_socket() || socket.uid() != uid {
        return Err("Unsafe TarraGon fallback socket".into());
    }
    Ok(())
}

fn verify_peer_uid(stream: &impl AsRawFd, expected_uid: u32) -> Result<(), String> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the fd is live, and credentials/length are valid writable buffers.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(format!(
            "SO_PEERCRED failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if length as usize != std::mem::size_of::<libc::ucred>() || credentials.uid != expected_uid {
        return Err(format!(
            "TarraGon peer uid {} does not match effective uid {expected_uid}",
            credentials.uid
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub enum TarragonCommand {
    Search(SearchChange),
    Select(TarragonSelection),
    Status,
    Reload,
}

#[derive(Debug, Clone)]
pub struct SearchInput {
    pub id: u64,
    pub text: String,
}

impl SearchInput {
    pub fn new(text: String) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            text,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SearchChange {
    Submit(SearchInput),
    /// Clearing one monitor's entry must not cancel another monitor's search.
    Forget(u64),
}

impl SearchChange {
    /// Update the replayable search and return the input to publish, if any.
    pub fn apply(self, current: &mut Option<SearchInput>) -> Option<&SearchInput> {
        match self {
            // The daemon does not acknowledge empty queries.
            Self::Submit(input) if input.text.trim().is_empty() => *current = None,
            Self::Submit(input) => return Some(current.insert(input)),
            Self::Forget(id) if current.as_ref().is_some_and(|input| input.id == id) => {
                *current = None
            }
            Self::Forget(_) => {}
        }
        None
    }
}

#[derive(Debug, Clone)]
pub enum TarragonEvent {
    Connection {
        connected: bool,
        message: Option<String>,
    },
    Results(TarragonSnapshot),
    Status(TarragonStatus),
    Reload {
        success: bool,
        message: String,
    },
    Error(String),
    QueryError {
        submission: u64,
        message: String,
    },
    Selection {
        owner: u64,
        success: bool,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct TarragonSelection {
    /// Process-unique activation identity; never serialized onto the wire.
    pub owner: u64,
    pub query_id: String,
    pub plugin: String,
    pub result_id: String,
    pub action: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TarragonSnapshot {
    #[serde(skip)]
    pub submission: u64,
    pub query_id: String,
    pub input: String,
    #[serde(default)]
    pub started_at_unix_ms: i64,
    #[serde(default)]
    pub plugins: HashMap<String, TarragonPluginState>,
    #[serde(default, deserialize_with = "deserialize_result_list")]
    pub list: Vec<TarragonResult>,
}

// Go encodes the nil slice as null until the first plugin returns results.
fn deserialize_result_list<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TarragonResult>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

impl TarragonSnapshot {
    pub fn pending(&self) -> bool {
        self.plugins
            .values()
            .any(|plugin| plugin.state == "pending")
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TarragonPluginState {
    pub state: String,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub elapsed_ms: f64,
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TarragonResult {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub preview_path: String,
    pub plugin: String,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub frecency_score: f64,
    #[serde(default)]
    pub actions: Vec<TarragonAction>,
}

impl TarragonResult {
    pub fn default_action(&self) -> Option<&TarragonAction> {
        self.actions
            .iter()
            .find(|action| action.default)
            .or_else(|| self.actions.first())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TarragonAction {
    pub name: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "type")]
    pub action_type: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TarragonStatus {
    #[serde(default)]
    pub connected: Vec<String>,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub plugins: Vec<TarragonPlugin>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TarragonPlugin {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub source: String,
    pub enabled: bool,
    pub connected: bool,
    pub lifecycle: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub require_prefix: bool,
    #[serde(default)]
    pub provides_general_suggestions: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub icon: String,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request<'a> {
    Query {
        client_id: &'a str,
        query_stream: &'a str,
        text: &'a str,
    },
    Select {
        client_id: &'a str,
        query_id: &'a str,
        plugin: &'a str,
        result_id: &'a str,
        action: &'a str,
    },
    Status {
        client_id: &'a str,
    },
    Reload {
        client_id: &'a str,
    },
    Detach {
        client_id: &'a str,
    },
}

/// The daemon acks every submitted query in order, including superseded ones.
/// Only the current submission may bind an ack to a displayable query ID.
#[derive(Default)]
struct Session {
    awaiting_ack: VecDeque<u64>,
    acknowledged: Option<(u64, String)>,
    pending_selection: Option<(u64, Instant)>,
}

impl Session {
    fn disconnected(&mut self, events: &Sender<TarragonEvent>) {
        if let Some((owner, _)) = self.pending_selection.take() {
            selection_failure(
                events,
                owner,
                "TarraGon action outcome is unknown; session ended",
            );
        }
    }

    async fn query(&mut self, transport: &mut Transport, input: &SearchInput) -> Result<()> {
        transport
            .send(Request::Query {
                client_id: CLIENT_ID,
                query_stream: "search",
                text: &input.text,
            })
            .await?;
        self.awaiting_ack.push_back(input.id);
        self.acknowledged = None;
        crate::latency::mark_write();
        Ok(())
    }

    /// Returns true only if this command produced input on the wire.
    async fn command(
        &mut self,
        command: TarragonCommand,
        transport: &mut Transport,
        current: &mut Option<SearchInput>,
        events: &Sender<TarragonEvent>,
    ) -> Result<bool> {
        let write_deadline = Instant::now() + IO_TIMEOUT;
        let request = match command {
            TarragonCommand::Search(change) => {
                let Some(input) = change.apply(current) else {
                    return Ok(false);
                };
                timeout_at(write_deadline, self.query(transport, input)).await??;
                return Ok(true);
            }
            TarragonCommand::Select(ref selection) => {
                if self.pending_selection.is_some() {
                    selection_failure(
                        events,
                        selection.owner,
                        "Another TarraGon action is still pending",
                    );
                    return Ok(false);
                }
                self.pending_selection = Some((selection.owner, write_deadline));
                Request::Select {
                    client_id: CLIENT_ID,
                    query_id: &selection.query_id,
                    plugin: &selection.plugin,
                    result_id: &selection.result_id,
                    action: &selection.action,
                }
            }
            TarragonCommand::Status => Request::Status {
                client_id: CLIENT_ID,
            },
            TarragonCommand::Reload => Request::Reload {
                client_id: CLIENT_ID,
            },
        };
        timeout_at(write_deadline, transport.send(request)).await??;
        Ok(true)
    }
}

fn selection_failure(events: &Sender<TarragonEvent>, owner: u64, message: &str) {
    let _ = events.try_send(TarragonEvent::Selection {
        owner,
        success: false,
        message: message.into(),
    });
}

pub fn start_listener(
    event_sender: Sender<TarragonEvent>,
) -> (Sender<TarragonCommand>, thread::JoinHandle<()>) {
    let (command_sender, command_receiver) = async_channel::unbounded();
    let handle = thread::spawn(move || {
        let mut current = None;
        let mut last_error = None;
        let mut retry = false;
        while !command_receiver.is_closed() {
            // A fresh runtime also drops the previous NATS driver's tasks and callbacks.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("TarraGon worker runtime");
            let outcome = runtime.block_on(run(
                &command_receiver,
                &event_sender,
                &mut current,
                retry,
                &mut last_error,
            ));
            match outcome {
                Ok(()) => break,
                Err(error) => {
                    let message = format!("TarraGon unavailable: {error:#}");
                    if last_error.as_ref() != Some(&message) {
                        let _ = event_sender.try_send(TarragonEvent::Connection {
                            connected: false,
                            message: Some(message.clone()),
                        });
                        last_error = Some(message);
                    }
                }
            }
            retry = true;
        }
    });
    (command_sender, handle)
}

async fn run(
    commands: &Receiver<TarragonCommand>,
    events: &Sender<TarragonEvent>,
    current: &mut Option<SearchInput>,
    retry: bool,
    last_error: &mut Option<String>,
) -> Result<()> {
    let open = async {
        if retry {
            sleep(RETRY_DELAY).await;
        }
        timeout(IO_TIMEOUT, Transport::open())
            .await
            .context("session handshake timed out")?
    };
    tokio::pin!(open);
    let mut transport = loop {
        tokio::select! {
            biased;
            cmd = commands.recv() => match cmd {
                Ok(TarragonCommand::Search(change)) => { change.apply(current); }
                Ok(TarragonCommand::Select(s)) => selection_failure(events, s.owner, "TarraGon is offline"),
                Ok(_) => {}
                Err(_) => return Ok(()),
            },
            transport = &mut open => break transport?,
        }
    };

    let mut session = Session::default();
    *last_error = None;
    let result = run_session(&mut transport, &mut session, commands, events, current).await;
    session.disconnected(events);
    transport.close().await;
    result
}

async fn run_session(
    transport: &mut Transport,
    session: &mut Session,
    commands: &Receiver<TarragonCommand>,
    events: &Sender<TarragonEvent>,
    current: &mut Option<SearchInput>,
) -> Result<()> {
    timeout(
        IO_TIMEOUT,
        transport.send(Request::Status {
            client_id: CLIENT_ID,
        }),
    )
    .await??;
    if let Some(input) = current {
        timeout(IO_TIMEOUT, session.query(transport, input)).await??;
    }
    let _ = events.try_send(TarragonEvent::Connection {
        connected: true,
        message: None,
    });
    let idle = Duration::from_secs(30);
    let mut keepalive = Instant::now() + idle;
    loop {
        let selection_deadline = session.pending_selection.map(|(_, deadline)| deadline);
        // Race the entire turn so unrelated traffic (including blocked writes) can't extend it.
        let turn = async {
            tokio::select! {
                cmd = commands.recv() => {
                    let Ok(cmd) = cmd else { return Ok(false); };
                    if session.command(cmd, transport, current, events).await? {
                        keepalive = Instant::now() + idle;
                    }
                }
                data = transport.receive() => {
                    handle_message(&data?, session, current.as_ref(), events);
                }
                _ = sleep_until(keepalive) => {
                    timeout(IO_TIMEOUT, transport.keepalive()).await??;
                    keepalive = Instant::now() + idle;
                }
            }
            Ok::<_, anyhow::Error>(true)
        };
        tokio::select! {
            biased;
            _ = sleep_until(selection_deadline.unwrap_or_else(Instant::now)), if selection_deadline.is_some() => {
                // Select replies carry no ID. Never reuse this session after a missing reply.
                bail!("TarraGon action acknowledgement timed out; outcome is unknown");
            }
            result = turn => {
                if !result? {
                    return Ok(());
                }
            }
        }
    }
}

fn handle_message(
    data: &[u8],
    session: &mut Session,
    current: Option<&SearchInput>,
    event_sender: &Sender<TarragonEvent>,
) {
    let Ok(message) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let query_id = message["query_id"].as_str();
    let active = current.filter(|input| {
        session
            .acknowledged
            .as_ref()
            .is_some_and(|(id, query)| *id == input.id && Some(query.as_str()) == query_id)
    });
    match message.get("type").and_then(|value| value.as_str()) {
        Some("ack") => {
            if let Some(query) = query_id
                && let Some(id) = session.awaiting_ack.pop_front()
                && current.is_some_and(|input| input.id == id)
            {
                session.acknowledged = Some((id, query.to_owned()));
            }
        }
        Some("update") => {
            let Some(input) = active else {
                return;
            };
            let Some(payload) = message.get("payload").and_then(|value| value.as_str()) else {
                return;
            };
            let Ok(decoded) = STANDARD.decode(payload) else {
                return;
            };
            if let Ok(mut snapshot) = serde_json::from_slice::<TarragonSnapshot>(&decoded)
                && Some(snapshot.query_id.as_str()) == query_id
                && snapshot.input == input.text
            {
                snapshot.submission = input.id;
                let _ = event_sender.try_send(TarragonEvent::Results(snapshot));
            }
        }
        Some("status") => {
            if let Ok(status) = serde_json::from_value::<TarragonStatus>(message) {
                let _ = event_sender.try_send(TarragonEvent::Status(status));
            }
        }
        Some("reload_response") => {
            let success = message
                .get("success")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let text = message
                .get("message")
                .and_then(|value| value.as_str())
                .unwrap_or("Reload failed");
            let _ = event_sender.try_send(TarragonEvent::Reload {
                success,
                message: text.to_owned(),
            });
        }
        Some("error") => {
            if let Some(error) = message.get("error").and_then(|value| value.as_str()) {
                if let Some(input) = active {
                    session.acknowledged = None;
                    let _ = event_sender.try_send(TarragonEvent::QueryError {
                        submission: input.id,
                        message: error.to_owned(),
                    });
                } else if query_id.is_none() {
                    let _ = event_sender.try_send(TarragonEvent::Error(error.to_owned()));
                }
            }
        }
        Some("select_response") => {
            let Some((owner, _)) = session
                .pending_selection
                .filter(|&(_, deadline)| Instant::now() < deadline)
            else {
                return;
            };
            session.pending_selection = None;
            let success = message
                .get("success")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let text = message
                .get("message")
                .and_then(|value| value.as_str())
                .unwrap_or(if success {
                    "Action completed"
                } else {
                    "Action failed"
                });
            let _ = event_sender.try_send(TarragonEvent::Selection {
                owner,
                success,
                message: text.to_owned(),
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    fn selection(owner: u64) -> TarragonCommand {
        TarragonCommand::Select(TarragonSelection {
            owner,
            query_id: "q".into(),
            plugin: "test".into(),
            result_id: "result".into(),
            action: "open".into(),
        })
    }

    fn unix_pair() -> (Transport, tokio::net::UnixStream) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (read, writer) = client.into_split();
        (
            Transport::Unix {
                lines: BufReader::new(read).lines(),
                writer,
            },
            server,
        )
    }

    #[tokio::test]
    async fn concurrent_selection_is_rejected_before_any_second_write() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (mut transport, server) = unix_pair();
        let (events, responses) = async_channel::unbounded();
        let mut session = Session::default();
        session
            .command(selection(1), &mut transport, &mut None, &events)
            .await
            .unwrap();
        let mut reader = BufReader::new(server);
        let mut first = String::new();
        reader.read_line(&mut first).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&first).unwrap()["type"],
            "select"
        );
        assert!(!first.contains("owner")); // Keep the public wire protocol unchanged.
        session
            .command(selection(2), &mut transport, &mut None, &events)
            .await
            .unwrap();
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection {
                owner: 2,
                success: false,
                ..
            }
        ));
        assert_eq!(
            reader.get_ref().try_read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        handle_message(
            br#"{"type":"select_response","success":true}"#,
            &mut session,
            None,
            &events,
        );
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection {
                owner: 1,
                success: true,
                ..
            }
        ));
        assert!(responses.try_recv().is_err());
    }

    #[tokio::test]
    async fn offline_activation_reports_failure_and_reconnect_can_select() {
        let (commands, receiver) = async_channel::unbounded();
        let (events, responses) = async_channel::unbounded();
        commands.try_send(selection(7)).unwrap();
        commands.close();
        run(&receiver, &events, &mut None, true, &mut None)
            .await
            .unwrap();
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection {
                owner: 7,
                success: false,
                ..
            }
        ));
        let mut session = Session::default();
        let (mut transport, _server) = unix_pair();
        session
            .command(selection(8), &mut transport, &mut None, &events)
            .await
            .unwrap();
        session.disconnected(&events);
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection {
                owner: 8,
                success: false,
                ..
            }
        ));
        let mut session = Session::default();
        let (mut transport, _server) = unix_pair();
        session
            .command(selection(9), &mut transport, &mut None, &events)
            .await
            .unwrap();
        assert_eq!(session.pending_selection.map(|(owner, _)| owner), Some(9));
    }

    #[tokio::test(start_paused = true)]
    async fn busy_transport_expires_selection_and_detaches() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut transport, peer) = unix_pair();
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        let (commands, receiver) = async_channel::unbounded();
        let (events, responses) = async_channel::unbounded();
        let mut session = Session::default();
        let mut current = None;
        commands.try_send(selection(11)).unwrap();

        let (result, ()) = tokio::join!(
            run_session(
                &mut transport,
                &mut session,
                &receiver,
                &events,
                &mut current
            ),
            async {
                for kind in ["status", "select"] {
                    let line = lines.next_line().await.unwrap().unwrap();
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&line).unwrap()["type"],
                        kind
                    );
                }
                assert!(matches!(
                    responses.try_recv().unwrap(),
                    TarragonEvent::Connection {
                        connected: true,
                        ..
                    }
                ));

                for _ in 0..4 {
                    tokio::time::advance(IO_TIMEOUT / 5).await;
                    commands.try_send(TarragonCommand::Status).unwrap();
                    let line = lines.next_line().await.unwrap().unwrap();
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&line).unwrap()["type"],
                        "status"
                    );
                    write.write_all(b"{\"type\":\"status\"}\n").await.unwrap();
                    assert!(matches!(
                        responses.recv().await.unwrap(),
                        TarragonEvent::Status(_)
                    ));
                }

                tokio::time::advance(IO_TIMEOUT / 5).await;
                write
                    .write_all(b"{\"type\":\"select_response\",\"success\":true}\n")
                    .await
                    .unwrap();
            }
        );
        assert!(result.unwrap_err().to_string().contains("timed out"));
        session.disconnected(&events);
        session.disconnected(&events);
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection { owner: 11, success: false, message }
                if message.contains("outcome is unknown")
        ));
        assert!(responses.try_recv().is_err());

        transport.close().await;
        let line = lines.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap()["type"],
            "detach"
        );
    }

    #[tokio::test]
    async fn failed_selection_write_releases_owner_on_disconnect() {
        let (mut transport, server) = unix_pair();
        drop(server);
        let (events, responses) = async_channel::unbounded();
        let mut session = Session::default();
        assert!(
            session
                .command(selection(1), &mut transport, &mut None, &events)
                .await
                .is_err()
        );
        session.disconnected(&events);
        assert_eq!(session.pending_selection, None);
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection {
                owner: 1,
                success: false,
                ..
            }
        ));
    }

    #[test]
    fn peer_verifier_accepts_our_uid_and_rejects_another_uid() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let uid = unsafe { libc::geteuid() };
        assert!(verify_peer_uid(&client, uid).is_ok());
        assert!(verify_peer_uid(&client, uid.wrapping_add(1)).is_err());
    }

    #[tokio::test]
    async fn private_socket_connect_and_fallback_metadata_checks() {
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        let dir = PathBuf::from(format!(
            "/tmp/opencode/mithshell-tarragon-test-{}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(self.0.join("ui.sock"));
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("ui.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let uid = unsafe { libc::geteuid() };
        assert!(validate_fallback_path(&path, uid).is_ok());
        assert!(validate_fallback_path(&path, uid.wrapping_add(1)).is_err());
        let _client = connect_verified(&path).await.unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        use std::io::Read;
        assert_eq!(
            (&server).read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_fallback_path(&path, uid).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("elsewhere", &path).unwrap();
        assert!(validate_fallback_path(&path, uid).is_err());
    }

    #[test]
    fn chooses_default_action_then_first_action() {
        let result = TarragonResult {
            id: "id".into(),
            label: "Label".into(),
            description: String::new(),
            icon: String::new(),
            category: String::new(),
            preview_path: String::new(),
            plugin: "plugin".into(),
            score: 0.0,
            frecency_score: 0.0,
            actions: vec![
                TarragonAction {
                    name: "secondary".into(),
                    default: false,
                    description: String::new(),
                    action_type: None,
                    query: None,
                },
                TarragonAction {
                    name: "open".into(),
                    default: true,
                    description: String::new(),
                    action_type: None,
                    query: None,
                },
            ],
        };
        assert_eq!(result.default_action().unwrap().name, "open");
    }

    #[test]
    fn parses_base64_aggregate_payload() {
        let payload = br#"{"query_id":"q-1","input":"term","started_at_unix_ms":42,"plugins":{"desktop_files":{"state":"done","count":1,"elapsed_ms":2.5}},"list":[{"id":"x","label":"Result","preview_path":"/tmp/x.png","plugin":"desktop_files","score":0.8,"frecency_score":0.2,"actions":[]}]}"#;
        let message = serde_json::json!({
            "type": "update",
            "query_id": "q-1",
            "payload": STANDARD.encode(payload),
        });
        let (sender, receiver) = async_channel::unbounded();
        let input = SearchInput::new("term".into());
        let mut session = Session {
            acknowledged: Some((input.id, "q-1".into())),
            ..Default::default()
        };
        handle_message(
            message.to_string().as_bytes(),
            &mut session,
            Some(&input),
            &sender,
        );
        let TarragonEvent::Results(snapshot) = receiver.try_recv().unwrap() else {
            panic!("expected results event");
        };
        assert_eq!(snapshot.input, "term");
        assert_eq!(snapshot.started_at_unix_ms, 42);
        assert_eq!(snapshot.list[0].label, "Result");
        assert_eq!(snapshot.list[0].preview_path, "/tmp/x.png");
        assert_eq!(snapshot.plugins["desktop_files"].count, 1);
    }

    #[tokio::test]
    async fn late_acks_and_updates_cannot_claim_a_repeated_search() {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (mut transport, peer) = unix_pair();
        let mut lines = BufReader::new(peer).lines();
        let (events, received) = async_channel::unbounded();
        let mut session = Session::default();
        let mut current = None;
        for text in ["a", "ab", "a"] {
            let input = SearchInput::new(text.into());
            session
                .command(
                    TarragonCommand::Search(SearchChange::Submit(input)),
                    &mut transport,
                    &mut current,
                    &events,
                )
                .await
                .unwrap();
            let line = lines.next_line().await.unwrap().unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["text"], text);
            assert_eq!(request["query_stream"], "search");
        }
        let mut deliver = |message: serde_json::Value| {
            handle_message(
                &serde_json::to_vec(&message).unwrap(),
                &mut session,
                current.as_ref(),
                &events,
            );
        };
        let update = |id, text, state| {
            let snapshot =
                json!({"query_id":id, "input":text, "list":null, "plugins":{"p":{"state":state}}});
            json!({"type":"update", "query_id":id, "payload":STANDARD.encode(snapshot.to_string())})
        };
        for (id, text) in [("old", "a"), ("middle", "ab")] {
            deliver(json!({"type":"ack","query_id":id}));
            deliver(update(id, text, "done"));
        }
        deliver(update("new", "a", "pending")); // Not acknowledged yet.
        deliver(json!({"type":"ack","query_id":"new"}));
        deliver(update("unrelated", "a", "done"));
        deliver(update("old", "a", "done"));
        deliver(json!({"type":"error","query_id":"old","error":"obsolete"}));
        assert!(received.try_recv().is_err());

        for state in ["pending", "empty"] {
            deliver(update("new", "a", state));
            let TarragonEvent::Results(snapshot) = received.try_recv().unwrap() else {
                panic!("missing current snapshot");
            };
            assert_eq!(snapshot.submission, current.as_ref().unwrap().id);
            assert_eq!(snapshot.pending(), state == "pending");
            assert!(snapshot.list.is_empty());
        }
    }

    #[test]
    fn scoped_error_finishes_only_its_query_and_the_session_accepts_another() {
        let first = SearchInput::new("too large".into());
        let mut session = Session {
            acknowledged: Some((first.id, "q".into())),
            ..Default::default()
        };
        let (events, received) = async_channel::unbounded();
        let error = br#"{"type":"error","query_id":"q","error":"snapshot too large"}"#;
        handle_message(error, &mut session, Some(&first), &events);
        assert!(
            matches!(received.try_recv().unwrap(), TarragonEvent::QueryError {submission, ..} if submission == first.id)
        );
        assert!(session.acknowledged.is_none());
        let next = SearchInput::new("small".into());
        session.awaiting_ack.push_back(next.id);
        handle_message(
            br#"{"type":"ack","query_id":"next"}"#,
            &mut session,
            Some(&next),
            &events,
        );
        handle_message(error, &mut session, Some(&next), &events);
        assert_eq!(session.acknowledged, Some((next.id, "next".into())));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn only_the_owning_search_can_clear_the_input_retained_for_reconnect() {
        let first = SearchInput::new("first monitor".into());
        let latest = SearchInput::new("second monitor".into());
        let mut current = Some(first.clone());
        SearchChange::Submit(latest.clone()).apply(&mut current);
        SearchChange::Forget(first.id).apply(&mut current);
        assert_eq!(current.as_ref().unwrap().id, latest.id);
        SearchChange::Forget(latest.id).apply(&mut current);
        assert!(current.is_none());
    }

    #[test]
    fn select_response_is_reported_once_per_pending_selection() {
        let message = serde_json::json!({
            "type": "select_response",
            "success": true,
            "message": "Launched",
        })
        .to_string();
        let (sender, receiver) = async_channel::unbounded();
        let mut session = Session::default();

        // No selection in flight: the response is ignored.
        handle_message(message.as_bytes(), &mut session, None, &sender);
        assert!(receiver.try_recv().is_err());

        session.pending_selection = Some((17, Instant::now() + IO_TIMEOUT));
        handle_message(message.as_bytes(), &mut session, None, &sender);
        let TarragonEvent::Selection {
            owner,
            success,
            message,
        } = receiver.try_recv().unwrap()
        else {
            panic!("expected selection event");
        };
        assert!(success);
        assert_eq!(owner, 17);
        assert_eq!(message, "Launched");

        // The owner is consumed, so a duplicate response is not reported again.
        handle_message(
            br#"{"type":"select_response","success":true}"#,
            &mut session,
            None,
            &sender,
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn late_reply_leaves_expired_owner_for_disconnect() {
        let (events, responses) = async_channel::unbounded();
        let mut session = Session {
            pending_selection: Some((18, Instant::now())),
            ..Default::default()
        };
        handle_message(
            br#"{"type":"select_response","success":true}"#,
            &mut session,
            None,
            &events,
        );
        assert!(responses.try_recv().is_err());
        session.disconnected(&events);
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection { owner: 18, success: false, message }
                if message.contains("outcome is unknown")
        ));
    }

    #[test]
    fn socket_override_env_var_wins_verbatim() {
        let path = resolve_ui_socket_path_from(
            Some(OsString::from("/custom/path.sock")),
            Some(OsString::from("/run/user/1000")),
            1000,
        );
        assert_eq!(path, PathBuf::from("/custom/path.sock"));
    }

    #[test]
    fn empty_socket_override_falls_through_to_xdg_runtime_dir() {
        let path = resolve_ui_socket_path_from(
            Some(OsString::new()),
            Some(OsString::from("/run/user/1000")),
            1000,
        );
        assert_eq!(path, PathBuf::from("/run/user/1000/tarragon/ui.sock"));
    }

    #[test]
    fn falls_back_to_xdg_runtime_dir_when_unset() {
        let path = resolve_ui_socket_path_from(None, Some(OsString::from("/run/user/1000")), 1000);
        assert_eq!(path, PathBuf::from("/run/user/1000/tarragon/ui.sock"));
    }

    #[test]
    fn falls_back_to_tmp_with_euid_when_neither_is_set() {
        let path = resolve_ui_socket_path_from(None, None, 1000);
        assert_eq!(path, PathBuf::from("/tmp/tarragon-1000/ui.sock"));
    }

    #[test]
    fn empty_xdg_runtime_dir_falls_through_to_tmp_fallback() {
        let path = resolve_ui_socket_path_from(None, Some(OsString::new()), 1000);
        assert_eq!(path, PathBuf::from("/tmp/tarragon-1000/ui.sock"));
    }

    #[test]
    fn parses_plugin_inventory_status() {
        let message = serde_json::json!({
            "type": "status",
            "connected": ["desktop_files"],
            "total": 2,
            "plugins": [{
                "name": "desktop_files",
                "description": "Applications",
                "enabled": true,
                "connected": true,
                "lifecycle": "on_demand_persistent",
                "prefix": "@app",
                "capabilities": ["suggest", "icon"]
            }]
        });
        let (sender, receiver) = async_channel::unbounded();
        handle_message(
            message.to_string().as_bytes(),
            &mut Session::default(),
            None,
            &sender,
        );
        let TarragonEvent::Status(status) = receiver.try_recv().unwrap() else {
            panic!("expected status event");
        };
        assert_eq!(status.total, 2);
        assert_eq!(status.plugins[0].prefix, "@app");
        assert_eq!(status.plugins[0].capabilities, ["suggest", "icon"]);
    }
}
