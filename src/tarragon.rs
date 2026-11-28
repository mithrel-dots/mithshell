use std::{
    collections::{HashMap, VecDeque},
    env,
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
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

use crate::ipc::verify_peer_uid;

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
    verify_peer_uid(&stream, uid).map_err(|error| format!("TarraGon: {error}"))?;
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

#[derive(Debug, Clone)]
pub enum TarragonCommand {
    Search(SearchChange),
    Select(TarragonSelection),
    Status,
    Reload,
    #[cfg(feature = "gpui-shell")]
    ScopedAction(ActionPermit, Box<TarragonCommand>),
}

#[cfg(feature = "gpui-shell")]
#[derive(Default)]
pub(crate) struct ActionGate(std::sync::Mutex<(u64, bool)>);

#[cfg(feature = "gpui-shell")]
impl ActionGate {
    pub(crate) fn set_locked(&self, locked: bool) {
        let mut state = self.0.lock().unwrap();
        if state.1 != locked {
            state.0 = state
                .0
                .checked_add(1)
                .expect("shell action generation exhausted");
            state.1 = locked;
        }
    }

    pub(crate) fn scope(self: &Arc<Self>, command: TarragonCommand) -> TarragonCommand {
        TarragonCommand::ScopedAction(self.permit(), Box::new(command))
    }

    pub(crate) fn permit(self: &Arc<Self>) -> ActionPermit {
        let generation = self.0.lock().unwrap().0;
        ActionPermit(self.clone(), generation)
    }

    #[cfg(test)]
    pub(crate) fn default_for_test() -> ActionPermit {
        Arc::new(Self::default()).permit()
    }
}

#[cfg(feature = "gpui-shell")]
#[derive(Clone)]
pub struct ActionPermit(Arc<ActionGate>, u64);

#[cfg(feature = "gpui-shell")]
impl std::fmt::Debug for ActionPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActionPermit")
    }
}

#[cfg(feature = "gpui-shell")]
impl ActionPermit {
    /// Claim a local dispatch step. Never hold the gate across a service call.
    pub(crate) fn is_current(&self) -> bool {
        self.if_current(|| ()).is_some()
    }

    pub(crate) fn if_current<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        let state = self.0.0.lock().unwrap();
        (*state == (self.1, false)).then(effect)
    }
}

#[derive(Debug, Clone)]
pub struct SearchInput {
    pub id: u64,
    pub text: String,
    pub destination: Option<Destination>,
    #[cfg(feature = "gpui-shell")]
    pub(crate) permit: Option<ActionPermit>,
}

impl SearchInput {
    pub fn new(text: String) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            text,
            destination: None,
            #[cfg(feature = "gpui-shell")]
            permit: None,
        }
    }

    fn can_replay(&self) -> bool {
        #[cfg(feature = "gpui-shell")]
        if self
            .permit
            .as_ref()
            .is_some_and(|permit| !permit.is_current())
        {
            return false;
        }
        true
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
    fn apply(self, current: &mut HashMap<u64, SearchInput>) -> Option<&SearchInput> {
        match self {
            Self::Submit(input) if input.destination.is_none() && input.text.trim().is_empty() => {
                None
            }
            Self::Submit(input) => {
                if !input.can_replay() {
                    return None;
                }
                let id = input.id;
                Some(current.entry(id).or_insert(input))
            }
            Self::Forget(id) => {
                current.remove(&id);
                None
            }
        }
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
        next: Option<Navigation>,
    },
    Progress {
        owner: u64,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct TarragonSelection {
    /// Process-unique activation identity, sent as the select's request_id.
    pub owner: u64,
    pub query_id: String,
    pub plugin: String,
    pub result_id: String,
    pub action: String,
    pub offer_id: Option<String>,
    pub no_frecency: bool,
    pub context: Option<String>,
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
            .find(|action| !action.secondary && action.default)
            .or_else(|| self.actions.iter().find(|action| !action.secondary))
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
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
    #[serde(default)]
    pub secondary: bool,
    pub offer_id: Option<String>,
    #[serde(default)]
    pub no_frecency: bool,
    pub destination: Option<Destination>,
    pub title: Option<String>,
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Destination {
    #[serde(skip)]
    pub issuer: String,
    pub plugin: String,
    #[serde(default)]
    pub text: String,
    pub context: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Navigation {
    Open {
        #[serde(default)]
        issuer: String,
        destination: Destination,
        title: Option<String>,
        placeholder: Option<String>,
    },
    Back,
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
        text: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        plugin: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<&'a str>,
        ui_features: &'a [&'a str],
    },
    End {
        query_id: &'a str,
    },
    Select {
        client_id: &'a str,
        query_id: &'a str,
        plugin: &'a str,
        result_id: &'a str,
        action: &'a str,
        request_id: String,
        ui_features: &'a [&'a str],
        #[serde(skip_serializing_if = "Option::is_none")]
        offer_id: Option<&'a str>,
        no_frecency: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<&'a str>,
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

/// Acks are ordered; snapshots and action outcomes can interleave across views.
#[derive(Default)]
struct Session {
    awaiting_ack: VecDeque<u64>,
    acknowledged: HashMap<String, u64>,
    // shortcut: serialize until receipt for ID-less daemons; queue clicks if receipt contention matters.
    pending_selection: Option<(u64, Instant)>,
    // Receipt assigns the daemon's action ID; the daemon owns the completion deadline.
    accepted: HashMap<String, u64>,
}

impl Session {
    fn disconnected(&mut self, events: &Sender<TarragonEvent>) {
        for (_, owner) in self.accepted.drain() {
            selection_failure(
                events,
                owner,
                "TarraGon action outcome is unknown; session ended",
            );
        }
        if let Some((owner, _)) = self.pending_selection.take() {
            selection_failure(
                events,
                owner,
                "TarraGon action outcome is unknown; session ended",
            );
        }
    }

    async fn query(&mut self, transport: &mut Transport, input: &SearchInput) -> Result<bool> {
        let request = Request::Query {
            client_id: CLIENT_ID,
            text: &input.text,
            plugin: input.destination.as_ref().map(|d| d.plugin.as_str()),
            context: input
                .destination
                .as_ref()
                .and_then(|d| d.context.as_deref()),
            ui_features: &["navigation", "action_offers"],
        };
        #[cfg(feature = "gpui-shell")]
        if let Some(permit) = &input.permit {
            if !transport.send_action(request, permit).await? {
                return Ok(false);
            }
        } else {
            transport.send(request).await?;
        }
        #[cfg(not(feature = "gpui-shell"))]
        transport.send(request).await?;
        self.awaiting_ack.push_back(input.id);
        crate::latency::mark_write();
        Ok(true)
    }

    /// Returns true only if this command produced input on the wire.
    async fn command(
        &mut self,
        command: TarragonCommand,
        transport: &mut Transport,
        current: &mut HashMap<u64, SearchInput>,
        events: &Sender<TarragonEvent>,
    ) -> Result<bool> {
        let write_deadline = Instant::now() + IO_TIMEOUT;
        #[cfg(feature = "gpui-shell")]
        let (command, permit) = match command {
            TarragonCommand::ScopedAction(permit, command) => (*command, Some(permit)),
            command => (command, None),
        };
        let request = match command {
            TarragonCommand::Search(change) => {
                if let SearchChange::Forget(id) = change {
                    current.remove(&id);
                    if let Some(query) = self
                        .acknowledged
                        .iter()
                        .find_map(|(q, &i)| (i == id).then(|| q.clone()))
                    {
                        self.acknowledged.remove(&query);
                        timeout_at(
                            write_deadline,
                            transport.send(Request::End { query_id: &query }),
                        )
                        .await??;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                let Some(input) = change.apply(current) else {
                    return Ok(false);
                };
                let id = input.id;
                let sent = timeout_at(write_deadline, self.query(transport, input)).await??;
                if !sent {
                    current.remove(&id);
                }
                return Ok(sent);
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
                    offer_id: selection.offer_id.as_deref(),
                    no_frecency: selection.no_frecency,
                    context: selection.context.as_deref(),
                    request_id: selection.owner.to_string(),
                    ui_features: &["action_progress", "navigation"],
                }
            }
            TarragonCommand::Status => Request::Status {
                client_id: CLIENT_ID,
            },
            TarragonCommand::Reload => Request::Reload {
                client_id: CLIENT_ID,
            },
            #[cfg(feature = "gpui-shell")]
            TarragonCommand::ScopedAction(..) => return Ok(false),
        };
        #[cfg(feature = "gpui-shell")]
        if let Some(permit) = permit {
            if timeout_at(write_deadline, transport.send_action(request, &permit)).await?? {
                return Ok(true);
            }
            if let TarragonCommand::Select(selection) = command {
                self.pending_selection = None;
                selection_failure(events, selection.owner, "Action cancelled by session lock");
            }
            return Ok(false);
        }
        timeout_at(write_deadline, transport.send(request)).await??;
        Ok(true)
    }
}

fn selection_failure(events: &Sender<TarragonEvent>, owner: u64, message: &str) {
    let _ = events.try_send(TarragonEvent::Selection {
        owner,
        success: false,
        message: message.into(),
        next: None,
    });
}

pub fn start_listener(
    event_sender: Sender<TarragonEvent>,
) -> (Sender<TarragonCommand>, thread::JoinHandle<()>) {
    spawn_listener(event_sender, Arc::default())
}

#[cfg(feature = "gpui-shell")]
pub(crate) struct Listener {
    pub(crate) sender: Sender<TarragonCommand>,
    worker: thread::JoinHandle<()>,
    deadline: Arc<OnceLock<Instant>>,
}

#[cfg(feature = "gpui-shell")]
impl Listener {
    pub(crate) fn start(events: Sender<TarragonEvent>) -> Self {
        let deadline = Arc::default();
        let (sender, worker) = spawn_listener(events, Arc::clone(&deadline));
        Self {
            sender,
            worker,
            deadline,
        }
    }

    pub(crate) fn begin_shutdown(&self) -> Instant {
        let deadline = *self.deadline.get_or_init(|| Instant::now() + IO_TIMEOUT);
        self.sender.close();
        deadline
    }

    pub(crate) fn shutdown(self) {
        let deadline = self.begin_shutdown();
        // Join on a separate thread: even runtime or thread-local teardown must fit the budget.
        let (done, joined) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(self.sender);
            let _ = done.send(self.worker.join());
        });
        match joined.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => log::warn!("TarraGon worker panicked during shutdown"),
            Err(_) => log::warn!("TarraGon shutdown deadline expired"),
        }
    }
}

fn spawn_listener(
    event_sender: Sender<TarragonEvent>,
    deadline: Arc<OnceLock<Instant>>,
) -> (Sender<TarragonCommand>, thread::JoinHandle<()>) {
    let (command_sender, command_receiver) = async_channel::unbounded();
    let handle = thread::spawn(move || {
        let mut current = HashMap::new();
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
                open_transport(retry),
                &mut last_error,
                &deadline,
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

async fn open_transport(retry: bool) -> Result<Transport> {
    if retry {
        sleep(RETRY_DELAY).await;
    }
    timeout(IO_TIMEOUT, Transport::open())
        .await
        .context("session handshake timed out")?
}

async fn run(
    commands: &Receiver<TarragonCommand>,
    events: &Sender<TarragonEvent>,
    current: &mut HashMap<u64, SearchInput>,
    open: impl Future<Output = Result<Transport>>,
    last_error: &mut Option<String>,
    shutdown: &OnceLock<Instant>,
) -> Result<()> {
    tokio::pin!(open);
    let mut transport = loop {
        if shutdown.get().is_some() {
            return Ok(());
        }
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
    let result = run_session(
        &mut transport,
        &mut session,
        commands,
        events,
        current,
        shutdown,
    )
    .await;
    if shutdown.get().is_none() {
        session.disconnected(events);
        // Opening another plugin is not consent to replay it after losing its session.
        current.retain(|_, input| {
            input.can_replay()
                && input
                    .destination
                    .as_ref()
                    .is_none_or(|d| d.issuer == d.plugin)
        });
    }
    let deadline = shutdown
        .get()
        .copied()
        .unwrap_or_else(|| Instant::now() + IO_TIMEOUT);
    transport.close(deadline).await;
    result
}

async fn run_session(
    transport: &mut Transport,
    session: &mut Session,
    commands: &Receiver<TarragonCommand>,
    events: &Sender<TarragonEvent>,
    current: &mut HashMap<u64, SearchInput>,
    shutdown: &OnceLock<Instant>,
) -> Result<()> {
    timeout(
        IO_TIMEOUT,
        transport.send(Request::Status {
            client_id: CLIENT_ID,
        }),
    )
    .await??;
    current.retain(|_, input| input.can_replay());
    for input in current.values() {
        if shutdown.get().is_some() {
            return Ok(());
        }
        timeout(IO_TIMEOUT, session.query(transport, input)).await??;
    }
    let _ = events.try_send(TarragonEvent::Connection {
        connected: true,
        message: None,
    });
    let idle = Duration::from_secs(30);
    let mut keepalive = Instant::now() + idle;
    while shutdown.get().is_none() {
        let selection_deadline = session.pending_selection.map(|(_, deadline)| deadline);
        // Race the entire turn so unrelated traffic (including blocked writes) can't extend it.
        let turn = async {
            tokio::select! {
                cmd = commands.recv() => match cmd {
                    Ok(cmd) if shutdown.get().is_none() => {
                        if session.command(cmd, transport, current, events).await? {
                            keepalive = Instant::now() + idle;
                        }
                    }
                    _ => return Ok(false),
                },
                data = transport.receive() => {
                    if let Some(closed) = handle_message(&data?, session, current, events) {
                        timeout(IO_TIMEOUT, transport.send(Request::End { query_id: &closed })).await??;
                    }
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
                // A missing receipt may also be a lost, untagged legacy outcome.
                bail!("TarraGon action acknowledgement timed out; outcome is unknown");
            }
            result = turn => {
                if !result? {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn handle_message(
    data: &[u8],
    session: &mut Session,
    current: &HashMap<u64, SearchInput>,
    event_sender: &Sender<TarragonEvent>,
) -> Option<String> {
    let message: serde_json::Value = serde_json::from_slice(data).ok()?;
    let query_id = message["query_id"].as_str();
    let active = query_id
        .and_then(|q| session.acknowledged.get(q))
        .and_then(|id| current.get(id));
    match message.get("type").and_then(|value| value.as_str()) {
        Some("ack") => {
            if let Some(query) = query_id
                && let Some(id) = session.awaiting_ack.pop_front()
            {
                if !current.contains_key(&id) {
                    return Some(query.to_owned());
                }
                session.acknowledged.insert(query.to_owned(), id);
            }
        }
        Some("update") => {
            let input = active?;
            let payload = message.get("payload")?.as_str()?;
            let decoded = STANDARD.decode(payload).ok()?;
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
                    session.acknowledged.remove(query_id?);
                    let _ = event_sender.try_send(TarragonEvent::QueryError {
                        submission: input.id,
                        message: error.to_owned(),
                    });
                } else if query_id.is_none() {
                    let _ = event_sender.try_send(TarragonEvent::Error(error.to_owned()));
                }
            }
        }
        Some("ok") => {
            let action = message["action_id"].as_str()?;
            let (owner, deadline) = session.pending_selection?;
            if Instant::now() < deadline && message["request_id"].as_str()? == owner.to_string() {
                session.pending_selection = None;
                session.accepted.insert(action.to_owned(), owner);
            }
        }
        Some("action_progress") => {
            let owner = *session.accepted.get(message["action_id"].as_str()?)?;
            let text = message["message"].as_str()?;
            let _ = event_sender.try_send(TarragonEvent::Progress {
                owner,
                message: text.into(),
            });
        }
        Some("select_response") => {
            let owner = if let Some(action) = message["action_id"].as_str() {
                session.accepted.remove(action)?
            } else {
                // Baseline daemons answer the single outstanding select without IDs.
                let (owner, deadline) = session.pending_selection?;
                if Instant::now() >= deadline
                    || message["request_id"]
                        .as_str()
                        .is_some_and(|id| id != owner.to_string())
                {
                    return None;
                }
                session.pending_selection = None;
                owner
            };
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
                next: serde_json::from_value(message["next"].clone()).ok(),
            });
        }
        _ => {}
    }
    None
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
            offer_id: None,
            no_frecency: false,
            context: None,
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

    #[cfg(feature = "gpui-shell")]
    fn scoped_query(gate: &Arc<ActionGate>, text: &str) -> SearchInput {
        SearchInput {
            permit: Some(gate.permit()),
            ..SearchInput::new(text.into())
        }
    }

    #[cfg(feature = "gpui-shell")]
    #[tokio::test]
    async fn query_waiting_for_its_first_unix_write_is_retired_by_lock() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let (mut transport, mut peer) = unix_pair();
        let Transport::Unix { writer, .. } = &mut transport else {
            unreachable!()
        };
        writer.writable().await.unwrap();
        let padding = [b' '; 4096];
        let mut filled = 0;
        loop {
            match writer.try_write(&padding) {
                Ok(count) => filled += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert!(filled > 0);
        let gate = Arc::new(ActionGate::default());
        let stale = scoped_query(&gate, "synthetic withheld query");
        let mut session = Session::default();
        {
            let mut blocked = std::pin::pin!(session.query(&mut transport, &stale));
            assert!(futures_util::poll!(&mut blocked).is_pending());
            gate.set_locked(true);
            gate.set_locked(false);
            let mut received = vec![0; filled];
            peer.read_exact(&mut received).await.unwrap();
            assert!(received.iter().all(|byte| *byte == b' '));
            assert!(!blocked.await.unwrap());
        }
        let fresh = scoped_query(&gate, "fresh 🙂e\u{301}");
        assert!(session.query(&mut transport, &fresh).await.unwrap());
        let mut lines = BufReader::new(peer).lines();
        let line = timeout(IO_TIMEOUT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let query: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(query["text"], fresh.text);
        assert_eq!(session.awaiting_ack, [fresh.id]);
    }

    #[cfg(feature = "gpui-shell")]
    #[tokio::test(start_paused = true)]
    async fn reconnect_replays_only_live_queries_and_still_cleans_up_while_locked() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let gate = Arc::new(ActionGate::default());
        let stale = scoped_query(&gate, "synthetic offline query");
        let queued = scoped_query(&gate, "synthetic still queued");
        let (commands, receiver) = async_channel::unbounded();
        let (events, received) = async_channel::unbounded();
        let (transport, peer) = unix_pair();
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        let (open, pending) = tokio::sync::oneshot::channel();
        let mut current = HashMap::new();
        let mut last_error = None;
        let shutdown = OnceLock::new();
        {
            let mut worker = std::pin::pin!(run(
                &receiver,
                &events,
                &mut current,
                async { Ok(pending.await.unwrap()) },
                &mut last_error,
                &shutdown,
            ));
            commands
                .try_send(TarragonCommand::Search(SearchChange::Submit(stale)))
                .unwrap();
            assert!(futures_util::poll!(&mut worker).is_pending());
            commands
                .try_send(TarragonCommand::Search(SearchChange::Submit(queued)))
                .unwrap();
            gate.set_locked(true);
            gate.set_locked(false);
            let forgotten = scoped_query(&gate, "synthetic already forgotten");
            let fresh = scoped_query(&gate, "fresh café 🙂");
            for input in [forgotten.clone(), fresh.clone()] {
                commands
                    .try_send(TarragonCommand::Search(SearchChange::Submit(input)))
                    .unwrap();
            }
            commands
                .try_send(TarragonCommand::Search(SearchChange::Forget(forgotten.id)))
                .unwrap();
            assert!(open.send(transport).is_ok());
            let (outcome, ()) = tokio::join!(worker, async {
                let expected = |line: String, kind: &str| {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["type"], kind);
                    request
                };
                expected(lines.next_line().await.unwrap().unwrap(), "status");
                let query = expected(lines.next_line().await.unwrap().unwrap(), "query");
                assert_eq!(query["text"], fresh.text);
                assert!(matches!(
                    received.recv().await.unwrap(),
                    TarragonEvent::Connection {
                        connected: true,
                        ..
                    }
                ));

                gate.set_locked(true);
                commands
                    .try_send(TarragonCommand::Search(SearchChange::Forget(fresh.id)))
                    .unwrap();
                write
                    .write_all(b"{\"type\":\"ack\",\"query_id\":\"fresh\"}\n")
                    .await
                    .unwrap();
                let end = expected(lines.next_line().await.unwrap().unwrap(), "end");
                assert_eq!(end["query_id"], "fresh");
                commands.close();
                expected(lines.next_line().await.unwrap().unwrap(), "detach");
            });
            outcome.unwrap();
        }
        assert!(current.is_empty());
    }

    #[cfg(feature = "gpui-shell")]
    #[tokio::test]
    async fn lock_retires_unsent_actions_even_after_the_gate_reopens() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (mut transport, peer) = unix_pair();
        let mut wire = BufReader::new(peer).lines();
        let gate = Arc::new(ActionGate::default());
        let mut session = Session::default();
        let mut queries = HashMap::new();
        let (events, received) = async_channel::unbounded();
        let on_wire = gate.scope(selection(1));
        let stale_select = gate.scope(selection(2));
        let stale_reload = gate.scope(TarragonCommand::Reload);
        assert!(
            session
                .command(on_wire, &mut transport, &mut queries, &events)
                .await
                .unwrap()
        );
        gate.set_locked(true);
        assert!(
            wire.next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("\"request_id\":\"1\"")
        );
        session.pending_selection = None;
        assert!(
            !session
                .command(stale_reload, &mut transport, &mut queries, &events)
                .await
                .unwrap()
        );
        gate.set_locked(false);
        assert!(
            !session
                .command(stale_select, &mut transport, &mut queries, &events)
                .await
                .unwrap()
        );
        assert!(matches!(
            received.try_recv().unwrap(),
            TarragonEvent::Selection {
                owner: 2,
                success: false,
                ..
            }
        ));
        assert!(
            session
                .command(
                    gate.scope(selection(3)),
                    &mut transport,
                    &mut queries,
                    &events
                )
                .await
                .unwrap()
        );
        assert!(
            wire.next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("\"request_id\":\"3\"")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn live_queries_and_a_slow_offer_share_one_session() {
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut transport, peer) = unix_pair();
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        let (commands, receiver) = async_channel::unbounded();
        let (events, received) = async_channel::unbounded();
        let watching = SearchInput::new("@anime".into());
        let episodes = SearchInput {
            destination: Some(Destination {
                issuer: "anime".into(),
                plugin: "anime".into(),
                context: Some("series:7".into()),
                text: String::new(),
            }),
            ..SearchInput::new(String::new())
        };
        for input in [&watching, &episodes] {
            commands
                .try_send(TarragonCommand::Search(SearchChange::Submit(input.clone())))
                .unwrap();
        }
        let mut current = HashMap::new();
        let mut session = Session::default();
        let shutdown = OnceLock::new();
        let (result, ()) = tokio::join!(
            run_session(
                &mut transport,
                &mut session,
                &receiver,
                &events,
                &mut current,
                &shutdown
            ),
            async {
                for (kind, input) in [
                    ("status", None),
                    ("query", Some(&watching)),
                    ("query", Some(&episodes)),
                ] {
                    let msg: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(msg["type"], kind);
                    if let Some(input) = input {
                        assert_eq!(msg["text"], input.text);
                        assert_eq!(msg["ui_features"], json!(["navigation", "action_offers"]));
                        if input.id == episodes.id {
                            assert_eq!(msg["plugin"], "anime");
                            assert_eq!(msg["context"], "series:7");
                        }
                    }
                }
                assert!(matches!(
                    received.recv().await.unwrap(),
                    TarragonEvent::Connection {
                        connected: true,
                        ..
                    }
                ));
                write.write_all(b"{\"type\":\"ack\",\"query_id\":\"watch\"}\n{\"type\":\"ack\",\"query_id\":\"eps\"}\n").await.unwrap();
                let mut select = match selection(42) {
                    TarragonCommand::Select(s) => s,
                    _ => unreachable!(),
                };
                select.query_id = "eps".into();
                select.plugin = "anime".into();
                select.action = "Queue URL".into();
                select.offer_id = Some("opaque".into());
                commands.try_send(TarragonCommand::Select(select)).unwrap();
                let msg: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(
                    msg,
                    json!({"type":"select","client_id":"mithshell","request_id":"42","ui_features":["action_progress","navigation"],"query_id":"eps","plugin":"anime","result_id":"result","action":"Queue URL","offer_id":"opaque","no_frecency":false})
                );
                write.write_all(b"{\"type\":\"ok\",\"action_id\":\"a\",\"request_id\":\"42\"}\n{\"type\":\"action_progress\",\"action_id\":\"a\",\"message\":\"Starting\"}\n").await.unwrap();
                assert!(
                    matches!(received.recv().await.unwrap(), TarragonEvent::Progress {owner:42, message} if message == "Starting")
                );
                tokio::time::advance(IO_TIMEOUT * 2).await;
                commands
                    .try_send(TarragonCommand::Search(SearchChange::Forget(episodes.id)))
                    .unwrap();
                let end: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(end, json!({"type":"end","query_id":"eps"}));
                for list in [json!([{"id":"7","plugin":"anime"}]), json!([])] {
                    let snapshot = json!({"query_id":"watch","input":"@anime","list":list,"plugins":{"anime":{"state":"done"}}});
                    let update = json!({"type":"update","query_id":"watch","payload":STANDARD.encode(snapshot.to_string())});
                    write
                        .write_all(format!("{update}\n").as_bytes())
                        .await
                        .unwrap();
                    let TarragonEvent::Results(snapshot) = received.recv().await.unwrap() else {
                        panic!("missing live update")
                    };
                    assert_eq!(snapshot.submission, watching.id);
                    assert_eq!(snapshot.list.len(), list.as_array().unwrap().len());
                }
                write.write_all(b"{\"type\":\"select_response\",\"action_id\":\"other\",\"success\":true}\n{\"type\":\"select_response\",\"action_id\":\"a\",\"success\":false,\"message\":\"Player failed\"}\n").await.unwrap();
                assert!(
                    matches!(received.recv().await.unwrap(), TarragonEvent::Selection {owner:42, success:false, message, ..} if message == "Player failed")
                );
                commands.close();
            }
        );
        result.unwrap();
    }

    #[tokio::test]
    async fn concurrent_selection_is_rejected_before_any_second_write() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (mut transport, server) = unix_pair();
        let (events, responses) = async_channel::unbounded();
        let mut session = Session::default();
        session
            .command(selection(1), &mut transport, &mut HashMap::new(), &events)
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
            .command(selection(2), &mut transport, &mut HashMap::new(), &events)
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
            &HashMap::new(),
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
        run(
            &receiver,
            &events,
            &mut HashMap::new(),
            std::future::pending(),
            &mut None,
            &OnceLock::new(),
        )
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
            .command(selection(8), &mut transport, &mut HashMap::new(), &events)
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
            .command(selection(9), &mut transport, &mut HashMap::new(), &events)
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
        let mut current = HashMap::new();
        let shutdown = OnceLock::new();
        commands.try_send(selection(11)).unwrap();

        let (result, ()) = tokio::join!(
            run_session(
                &mut transport,
                &mut session,
                &receiver,
                &events,
                &mut current,
                &shutdown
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
            TarragonEvent::Selection { owner: 11, success: false, message, .. }
                if message.contains("outcome is unknown")
        ));
        assert!(responses.try_recv().is_err());

        transport.close(Instant::now() + IO_TIMEOUT).await;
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
                .command(selection(1), &mut transport, &mut HashMap::new(), &events)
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

    #[tokio::test]
    async fn peer_verifier_accepts_our_uid_and_rejects_another_uid() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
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
                    ..Default::default()
                },
                TarragonAction {
                    name: "open".into(),
                    default: true,
                    description: String::new(),
                    action_type: None,
                    query: None,
                    ..Default::default()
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
            acknowledged: HashMap::from([("q-1".into(), input.id)]),
            ..Default::default()
        };
        handle_message(
            message.to_string().as_bytes(),
            &mut session,
            &HashMap::from([(input.id, input)]),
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
        let mut current = HashMap::new();
        for text in ["a", "ab", "a"] {
            for id in current.keys().copied().collect::<Vec<_>>() {
                session
                    .command(
                        TarragonCommand::Search(SearchChange::Forget(id)),
                        &mut transport,
                        &mut current,
                        &events,
                    )
                    .await
                    .unwrap();
            }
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
            assert!(request.get("query_stream").is_none());
        }
        let mut deliver = |message: serde_json::Value| {
            handle_message(
                &serde_json::to_vec(&message).unwrap(),
                &mut session,
                &current,
                &events,
            )
        };
        let update = |id, text, state| {
            let snapshot =
                json!({"query_id":id, "input":text, "list":null, "plugins":{"p":{"state":state}}});
            json!({"type":"update", "query_id":id, "payload":STANDARD.encode(snapshot.to_string())})
        };
        for (id, text) in [("old", "a"), ("middle", "ab")] {
            assert_eq!(
                deliver(json!({"type":"ack","query_id":id})).as_deref(),
                Some(id)
            );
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
            assert!(current.contains_key(&snapshot.submission));
            assert_eq!(snapshot.pending(), state == "pending");
            assert!(snapshot.list.is_empty());
        }
    }

    #[test]
    fn scoped_error_finishes_only_its_query_and_the_session_accepts_another() {
        let first = SearchInput::new("too large".into());
        let mut session = Session {
            acknowledged: HashMap::from([("q".into(), first.id)]),
            ..Default::default()
        };
        let (events, received) = async_channel::unbounded();
        let error = br#"{"type":"error","query_id":"q","error":"snapshot too large"}"#;
        handle_message(
            error,
            &mut session,
            &HashMap::from([(first.id, first.clone())]),
            &events,
        );
        assert!(
            matches!(received.try_recv().unwrap(), TarragonEvent::QueryError {submission, ..} if submission == first.id)
        );
        assert!(session.acknowledged.is_empty());
        let next = SearchInput::new("small".into());
        session.awaiting_ack.push_back(next.id);
        handle_message(
            br#"{"type":"ack","query_id":"next"}"#,
            &mut session,
            &HashMap::from([(next.id, next.clone())]),
            &events,
        );
        handle_message(
            error,
            &mut session,
            &HashMap::from([(next.id, next.clone())]),
            &events,
        );
        assert_eq!(session.acknowledged.get("next"), Some(&next.id));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn only_the_owning_search_can_clear_the_input_retained_for_reconnect() {
        let first = SearchInput::new("first monitor".into());
        let latest = SearchInput::new("second monitor".into());
        let mut current = HashMap::from([(first.id, first.clone())]);
        SearchChange::Submit(latest.clone()).apply(&mut current);
        SearchChange::Forget(first.id).apply(&mut current);
        assert!(current.contains_key(&latest.id));
        SearchChange::Forget(latest.id).apply(&mut current);
        assert!(current.is_empty());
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
        handle_message(message.as_bytes(), &mut session, &HashMap::new(), &sender);
        assert!(receiver.try_recv().is_err());

        session.pending_selection = Some((17, Instant::now() + IO_TIMEOUT));
        handle_message(message.as_bytes(), &mut session, &HashMap::new(), &sender);
        let TarragonEvent::Selection {
            owner,
            success,
            message,
            ..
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
            &HashMap::new(),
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
            &HashMap::new(),
            &events,
        );
        assert!(responses.try_recv().is_err());
        session.disconnected(&events);
        assert!(matches!(
            responses.try_recv().unwrap(),
            TarragonEvent::Selection { owner: 18, success: false, message, .. }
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
            &HashMap::new(),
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
