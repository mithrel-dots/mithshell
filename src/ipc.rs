use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use async_channel::Sender;
use gio::prelude::{SocketExt, UnixSocketAddressExt};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    runtime::Builder,
    task::JoinSet,
    time::{Instant, sleep, timeout_at},
};

use crate::config::{ThemeMode, ThemeSource};

pub const PROTOCOL_VERSION: u8 = 1;
pub(crate) const MAX_CLIENTS: usize = 16;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const IPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub version: u8,
    pub command: IpcCommand,
}

#[derive(Serialize, Deserialize)]
struct WireRequest<T> {
    #[serde(flatten)]
    request: T,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline_monotonic_us: Option<i64>,
}

impl Request {
    pub fn new(command: IpcCommand) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            command,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum IpcCommand {
    OverviewSettings,
    OverviewColumn {
        monitor: String,
    },
    ToggleWidgets,
    Toggle {
        monitor: MonitorTarget,
    },
    Open {
        monitor: MonitorTarget,
    },
    Search {
        monitor: MonitorTarget,
    },
    Weather {
        monitor: MonitorTarget,
    },
    Close {
        monitor: MonitorTarget,
    },
    Osd {
        monitor: MonitorTarget,
        kind: OsdKind,
        value: Option<u8>,
        timeout_ms: u64,
    },
    Lock,
    Unlock,
    Reload,
    Inhibit {
        duration_ms: Option<u64>,
    },
    Status,
    Latency {
        reset: bool,
    },
    ThemeSet {
        source: ThemeSource,
        mode: Option<ThemeMode>,
        persist: bool,
    },
    ThemeMode {
        mode: ThemeMode,
        persist: bool,
    },
    ThemeCurrent,
    ThemeReset,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorTarget {
    Focused,
    All,
    Named(String),
}

impl MonitorTarget {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "focused" => Ok(Self::Focused),
            "all" => Ok(Self::All),
            value if value.trim().is_empty() => bail!("monitor target cannot be empty"),
            value => Ok(Self::Named(value.to_owned())),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OsdKind {
    Volume,
    Brightness,
    Workspace,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug)]
pub struct IncomingRequest {
    request: Request,
    lifetime: RequestLifetime,
}

#[derive(Debug, Clone)]
pub(crate) struct RequestLifetime {
    respond_to: Sender<Response>,
    deadline: Instant,
    client_deadline_us: Option<i64>,
    peer: Weak<OwnedFd>,
}

impl IncomingRequest {
    pub(crate) async fn dispatch(
        self,
        handle: impl AsyncFnOnce(IpcCommand, &RequestLifetime) -> Response,
    ) {
        if self.lifetime.is_valid() {
            let response = handle(self.request.command, &self.lifetime).await;
            let _ = self.lifetime.respond_to.try_send(response);
        }
    }
}

// Retain the verified peer across the response, independently of the RPC deadline.
pub(crate) struct OverviewPeer(Arc<OwnedFd>);
impl OverviewPeer {
    pub(crate) fn connected(&self) -> bool {
        peer_is_connected(&self.0)
    }
}

impl RequestLifetime {
    pub(crate) fn overview_peer(&self) -> Result<OverviewPeer> {
        ensure!(self.is_valid(), "overview request expired");
        Ok(OverviewPeer(
            self.peer.upgrade().context("overview disconnected")?,
        ))
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub(crate) fn is_valid(&self) -> bool {
        !self.respond_to.is_closed()
            && self
                .peer
                .upgrade()
                .is_some_and(|peer| peer_is_connected(&peer))
            && Instant::now() < self.deadline
            && self
                .client_deadline_us
                .is_none_or(|deadline| glib::monotonic_time() < deadline)
    }
}

fn peer_is_connected(peer: &OwnedFd) -> bool {
    let mut status = libc::pollfd {
        fd: peer.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // A full close reports HUP even without requested events; a write half-close does not.
    // SAFETY: status is a single writable pollfd holding a live fd, and poll never waits.
    (unsafe { libc::poll(&mut status, 1, 0) }) == 0
}

impl Response {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(message: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            ok: true,
            message: message.into(),
            data: Some(data),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            data: None,
        }
    }
}

pub fn send(socket_path: &Path, request: &Request) -> Result<Response> {
    exchange(socket_path, request, IPC_TIMEOUT).map(|(response, _)| response)
}

pub(crate) fn overview_settings(path: &Path) -> Result<crate::config::OverviewConfig> {
    let (response, _) = exchange(
        path,
        &Request::new(IpcCommand::OverviewSettings),
        Duration::from_millis(150),
    )?;
    serde_json::from_value(response.data.context("overview settings unavailable")?)
        .context("invalid overview settings")
}

pub(crate) fn overview_column(
    path: &Path,
    monitor: &str,
) -> Result<std::os::unix::net::UnixStream> {
    let request = Request::new(IpcCommand::OverviewColumn {
        monitor: monitor.into(),
    });
    let (response, stream) = exchange(path, &request, Duration::from_millis(350))?;
    ensure!(response.ok, "{}", response.message);
    Ok(stream)
}

fn exchange(
    socket_path: &Path,
    request: &Request,
    timeout: Duration,
) -> Result<(Response, std::os::unix::net::UnixStream)> {
    let request = WireRequest {
        request,
        deadline_monotonic_us: Some(glib::monotonic_time() + timeout.as_micros() as i64),
    };
    let deadline = Instant::now() + timeout;
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            timeout_at(deadline, async {
                let data = encode_frame(&request, MAX_REQUEST_BYTES)?.with_context(|| {
                    format!("IPC request exceeds the {MAX_REQUEST_BYTES}-byte frame limit")
                })?;
                let mut stream = UnixStream::connect(socket_path)
                    .await
                    .with_context(|| format!("failed to connect to {}", socket_path.display()))?;
                verify_peer_is_this_user(&stream).context("rejected IPC server")?;
                stream
                    .write_all(&data)
                    .await
                    .context("failed to send IPC request")?;
                let line = read_frame(&mut stream, MAX_RESPONSE_BYTES)
                    .await
                    .context("failed to read IPC response")?;
                Ok((
                    serde_json::from_slice(&line).context("failed to decode IPC response")?,
                    stream.into_std()?,
                ))
            })
            .await
            .context("IPC exchange timed out")?
        })
}

pub fn start_server(
    listener: std::os::unix::net::UnixListener,
    sender: Sender<IncomingRequest>,
) -> Result<thread::JoinHandle<()>> {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    listener.set_nonblocking(true)?;
    let listener = {
        let _guard = runtime.enter();
        UnixListener::from_std(listener)?
    };
    Ok(thread::spawn(move || {
        runtime.block_on(serve(listener, sender))
    }))
}

async fn serve(listener: UnixListener, sender: Sender<IncomingRequest>) {
    debug!("listening for shell IPC on {:?}", listener.local_addr());
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = clients.join_next(), if !clients.is_empty() => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => warn!("shell IPC request failed: {error:#}"),
                    Err(error) => warn!("shell IPC task failed: {error}"),
                }
            }
            connection = listener.accept(), if clients.len() < MAX_CLIENTS => {
                match connection {
                    Ok((stream, _)) => {
                        let deadline = Instant::now() + IPC_TIMEOUT;
                        clients.spawn(handle_connection(stream, sender.clone(), deadline));
                    }
                    Err(error) => {
                        warn!("failed to accept shell IPC connection: {error}");
                        sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
}

async fn read_frame(stream: &mut UnixStream, limit: usize) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    BufReader::new(stream.take((limit + 1) as u64))
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(line.len() <= limit, "IPC frame exceeds {limit} bytes");
    ensure!(line.last() == Some(&b'\n'), "incomplete IPC frame");
    Ok(line)
}

struct FrameBuffer {
    data: Vec<u8>,
    limit: usize,
}

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Keep room for the newline, and cap growth as well as the byte count.
        if bytes.len() >= self.limit - self.data.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let needed = self.data.len() + bytes.len() + 1;
        if needed > self.data.capacity() {
            self.data
                .reserve_exact(needed.next_power_of_two().min(self.limit) - self.data.len());
        }
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_frame(
    value: &impl Serialize,
    limit: usize,
) -> Result<Option<Vec<u8>>, serde_json::Error> {
    let mut buffer = FrameBuffer {
        data: Vec::new(),
        limit,
    };
    match serde_json::to_writer(&mut buffer, value) {
        Ok(()) => {
            buffer.data.push(b'\n');
            Ok(Some(buffer.data))
        }
        Err(error) if error.io_error_kind() == Some(io::ErrorKind::WriteZero) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn handle_connection(
    mut stream: UnixStream,
    sender: Sender<IncomingRequest>,
    deadline: Instant,
) -> Result<()> {
    verify_peer_is_this_user(&stream).context("rejected IPC connection")?;
    let line = timeout_at(deadline, read_frame(&mut stream, MAX_REQUEST_BYTES))
        .await
        .context("IPC exchange timed out")?
        .context("failed to read IPC request")?;
    let WireRequest {
        request,
        deadline_monotonic_us,
    } = serde_json::from_slice::<WireRequest<Request>>(&line)
        .context("failed to decode IPC request")?;
    let now = Instant::now();
    let deadline = deadline_monotonic_us.map_or(deadline, |client_deadline| {
        let remaining = client_deadline
            .saturating_sub(glib::monotonic_time())
            .max(0) as u64;
        deadline.min(now + Duration::from_micros(remaining).min(IPC_TIMEOUT))
    });
    ensure!(now < deadline, "IPC exchange timed out");

    timeout_at(deadline, async {
        let response = if request.version == PROTOCOL_VERSION {
            let (respond_to, responses) = async_channel::bounded(1);
            let peer = Arc::new(stream.as_fd().try_clone_to_owned()?);
            sender
                .send(IncomingRequest {
                    request,
                    lifetime: RequestLifetime {
                        respond_to,
                        deadline,
                        client_deadline_us: deadline_monotonic_us,
                        peer: Arc::downgrade(&peer),
                    },
                })
                .await
                .context("shell command loop is not running")?;
            responses
                .recv()
                .await
                .context("shell command loop did not answer")?
        } else {
            Response::error(format!(
                "unsupported protocol version {}; expected {PROTOCOL_VERSION}",
                request.version
            ))
        };
        let data = match encode_frame(&response, MAX_RESPONSE_BYTES)? {
            Some(data) => data,
            None => {
                let error = Response::error(format!(
                    "IPC response exceeds the {MAX_RESPONSE_BYTES}-byte frame limit"
                ));
                encode_frame(&error, MAX_RESPONSE_BYTES)?
                    .context("IPC error response exceeds the frame limit")?
            }
        };
        stream
            .write_all(&data)
            .await
            .context("failed to send IPC response")
    })
    .await
    .context("IPC exchange timed out")?
}

pub fn bind_runtime_socket(path: &Path) -> Result<std::os::unix::net::UnixListener> {
    let absolute = std::path::absolute(path)?;
    let parent = absolute
        .parent()
        .context("IPC socket path has no parent directory")?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let ancestors: Vec<_> = parent.ancestors().collect();
    for directory in ancestors.into_iter().rev() {
        let metadata = match fs::symlink_metadata(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o700).create(directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("failed to create {}", directory.display()));
                    }
                }
                fs::symlink_metadata(directory)
            }
            result => result,
        }
        .with_context(|| format!("failed to inspect {}", directory.display()))?;
        // A sticky ancestor such as /tmp cannot have its trusted child replaced by another UID.
        let trusted = if directory == parent {
            metadata.uid() == uid && metadata.mode() & 0o022 == 0
        } else {
            (metadata.uid() == uid || metadata.uid() == 0)
                && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0)
        };
        if !metadata.is_dir() || !trusted {
            bail!("unsafe IPC directory {}", directory.display());
        }
    }

    let mut lock_name = OsString::from(".");
    lock_name.push(
        absolute
            .file_name()
            .context("IPC socket path has no file name")?,
    );
    lock_name.push(".mithshell-lock");
    let lock_path = parent.join(lock_name);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)
        .with_context(|| format!("failed to open IPC startup lock {}", lock_path.display()))?;
    let metadata = lock.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == uid
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1,
        "unsafe IPC startup lock {}",
        lock_path.display()
    );
    // Keep a stable lock inode across starts, including while no daemon is running.
    lock.try_lock()
        .with_context(|| format!("failed to lock IPC startup file {}", lock_path.display()))?;

    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() || metadata.uid() != uid {
                bail!("refusing to replace IPC path {}", path.display());
            }
            ensure!(
                socket_is_stale(path)
                    .with_context(|| format!("failed to probe IPC socket {}", path.display()))?,
                "another mithshell daemon is already running"
            );
            let current = fs::symlink_metadata(path)?;
            if (current.dev(), current.ino()) != (metadata.dev(), metadata.ino()) {
                bail!("IPC path changed while probing {}", path.display());
            }
            fs::remove_file(path)
                .with_context(|| format!("failed to remove stale socket {}", path.display()))?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }

    let listener = std::os::unix::net::UnixListener::bind(path)
        .with_context(|| format!("failed to bind {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to protect {}", path.display()))?;
    Ok(listener)
}

fn socket_is_stale(path: &Path) -> Result<bool> {
    // GIO can truncate long paths; validate before constructing its address.
    std::os::unix::net::SocketAddr::from_pathname(path)?;
    let address = gio::UnixSocketAddress::new(path);
    ensure!(
        address.path_len() == path.as_os_str().len(),
        "IPC socket path was truncated"
    );
    let socket = gio::Socket::new(
        gio::SocketFamily::Unix,
        gio::SocketType::Stream,
        gio::SocketProtocol::Default,
    )?;
    socket.set_blocking(false);
    // A pending connection (including a full accept queue) is never evidence of a stale socket.
    match socket.connect(&address, gio::Cancellable::NONE) {
        Ok(()) => Ok(false),
        Err(error) if error.matches(gio::IOErrorEnum::ConnectionRefused) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Rejects a connection that did not come from this process's own uid.
///
/// The socket is already restricted to this user by the file (`0600`)
/// permissions set up in [`bind_runtime_socket`], so this is redundant. It matters
/// for the commands that bypass authentication -- most notably
/// [`IpcCommand::Unlock`] -- where "redundant" is exactly the property a
/// security boundary should have: a bug in one layer (a misconfigured
/// runtime dir, an unexpected setuid path) should not by itself be enough
/// to unlock the session.
fn verify_peer_is_this_user(stream: &UnixStream) -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    verify_peer_uid(stream, unsafe { libc::geteuid() })
}

pub(crate) fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> Result<()> {
    let uid = stream
        .peer_cred()
        .context("failed to read Unix peer credentials")?
        .uid();
    ensure!(
        uid == expected_uid,
        "peer uid {uid} does not match effective uid {expected_uid}"
    );
    Ok(())
}

pub fn socket_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    override_path.map_or_else(crate::config::default_socket_path, Ok)
}

#[cfg(test)]
mod tests {
    use tokio::time::timeout;

    use super::*;
    use crate::rune_shell::run;

    struct SocketFixture(PathBuf);

    impl SocketFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "mithshell-ipc-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for SocketFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn preserves_other_files_and_directory_permissions() {
        let fixture = SocketFixture::new();
        fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o755)).unwrap();
        let path = fixture.0.join("ipc.sock");
        fs::write(&path, b"keep me").unwrap();
        assert!(bind_runtime_socket(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep me");
        fs::remove_file(&path).unwrap();

        let target = fixture.0.join("missing");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(bind_runtime_socket(&path).is_err());
        assert_eq!(fs::read_link(&path).unwrap(), target);
        fs::remove_file(&path).unwrap();

        let _listener = bind_runtime_socket(&path).unwrap();
        assert_eq!(fs::metadata(&fixture.0).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn rejects_untrusted_socket_directories() {
        let fixture = SocketFixture::new();
        let directory = fixture.0.join("writable");
        let child = directory.join("private");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&child)
            .unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();
        let path = child.join("ipc.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(bind_runtime_socket(&path).is_err());
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());
        assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o777);

        let alias = fixture.0.join("alias");
        std::os::unix::fs::symlink(&fixture.0, &alias).unwrap();
        assert!(bind_runtime_socket(&alias.join("ipc.sock")).is_err());
        assert!(!fixture.0.join("ipc.sock").exists());
    }

    #[test]
    fn concurrent_starts_recover_only_a_stale_socket() {
        let fixture = SocketFixture::new();
        let path = fixture.0.join("new/private/ipc.sock");
        drop(bind_runtime_socket(&path).unwrap());
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );

        let barrier = std::sync::Barrier::new(2);
        let (first, second) = thread::scope(|scope| {
            let start = || {
                barrier.wait();
                bind_runtime_socket(&path)
            };
            let first = scope.spawn(start);
            let second = scope.spawn(start);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_ne!(first.is_ok(), second.is_ok());
        let listener = first.or(second).unwrap();
        assert!(bind_runtime_socket(&path).is_err());
        let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn startup_lock_is_private_and_unsafe_lock_entries_are_preserved() {
        let fixture = SocketFixture::new();
        fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o755)).unwrap();
        let path = fixture.0.join("ipc.sock");
        let lock = fixture.0.join(".ipc.sock.mithshell-lock");
        drop(bind_runtime_socket(&path).unwrap());
        assert_eq!(fs::metadata(&lock).unwrap().mode() & 0o777, 0o600);
        let original = fs::symlink_metadata(&path).unwrap().ino();

        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(bind_runtime_socket(&path).is_err());
        assert_eq!(fs::metadata(&lock).unwrap().mode() & 0o777, 0o644);

        let target = fixture.0.join("other");
        fs::write(&target, b"keep me").unwrap();
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&target, &lock).unwrap();
        assert!(bind_runtime_socket(&path).is_err());
        assert_eq!(fs::read_link(&lock).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"keep me");
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), original);
        assert_eq!(fs::metadata(&fixture.0).unwrap().mode() & 0o777, 0o755);
    }

    #[test]
    fn a_full_accept_queue_does_not_make_an_active_socket_stale() {
        let fixture = SocketFixture::new();
        let path = fixture.0.join("ipc.sock");
        let address = gio::UnixSocketAddress::new(&path);
        let socket = || {
            let socket = gio::Socket::new(
                gio::SocketFamily::Unix,
                gio::SocketType::Stream,
                gio::SocketProtocol::Default,
            )
            .unwrap();
            socket.set_blocking(false);
            socket
        };
        let listener = socket();
        listener.bind(&address, false).unwrap();
        listener.set_listen_backlog(1);
        listener.listen().unwrap();
        let queued = [socket(), socket()];
        for client in &queued {
            client.connect(&address, gio::Cancellable::NONE).unwrap();
        }

        assert!(socket_is_stale(&path).is_err());
        let before = fs::symlink_metadata(&path).unwrap();
        assert!(bind_runtime_socket(&path).is_err());
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), before.ino());
    }

    #[test]
    fn encoded_frame_limit_includes_json_escaping_and_newline() {
        let encoded = encode_frame(&"x\n", 6).unwrap().unwrap();
        assert_eq!(encoded, b"\"x\\n\"\n");
        assert!(encoded.capacity() <= 6);
        assert!(encode_frame(&"x\n", 5).unwrap().is_none());
    }

    #[test]
    fn request_deadline_is_compatible_with_legacy_json() {
        let request = Request::new(IpcCommand::Unlock);
        let legacy = serde_json::to_vec(&request).unwrap();
        let decoded = serde_json::from_slice::<WireRequest<Request>>(&legacy).unwrap();
        assert_eq!(decoded.request, request);
        assert_eq!(decoded.deadline_monotonic_us, None);

        let wire = WireRequest {
            request: &request,
            deadline_monotonic_us: Some(123),
        };
        let encoded = serde_json::to_vec(&wire).unwrap();
        assert_eq!(
            serde_json::from_slice::<Request>(&encoded).unwrap(),
            request
        );
        assert_eq!(
            serde_json::from_slice::<WireRequest<Request>>(&encoded)
                .unwrap()
                .deadline_monotonic_us,
            Some(123)
        );
    }

    #[tokio::test]
    async fn requires_a_newline_within_the_frame_limit() {
        for (bytes, expected_error) in [
            (&b"123\n"[..], None),
            (&b"1234\n"[..], Some("IPC frame exceeds 4 bytes")),
            (&b"123"[..], Some("incomplete IPC frame")),
        ] {
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(bytes).await.unwrap();
            writer.shutdown().await.unwrap();
            let frame = read_frame(&mut reader, 4).await;
            if let Some(error) = expected_error {
                assert_eq!(frame.unwrap_err().to_string(), error);
            } else {
                assert_eq!(frame.unwrap(), bytes);
            }
        }
    }

    #[tokio::test]
    async fn overview_peer_outlives_reply_until_client_closes() {
        let fixture = SocketFixture::new();
        let path = fixture.0.join("overview.sock");
        let listener = bind_runtime_socket(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (sender, commands) = async_channel::bounded(MAX_CLIENTS);
        let server = tokio::spawn(serve(UnixListener::from_std(listener).unwrap(), sender));
        let client = tokio::task::spawn_blocking(move || overview_column(&path, "DP-2"));
        let incoming = timeout(Duration::from_secs(2), commands.recv())
            .await
            .unwrap()
            .unwrap();
        let mut retained = None;
        incoming
            .dispatch(async |command, lifetime| {
                assert_eq!(
                    command,
                    IpcCommand::OverviewColumn {
                        monitor: "DP-2".into()
                    }
                );
                retained = Some(lifetime.overview_peer().unwrap());
                Response::ok("opened")
            })
            .await;
        let stream = client.await.unwrap().unwrap();
        let peer = retained.unwrap();
        assert!(peer.connected());
        drop(stream);
        // Another test that is starting a program holds a copy of the socket until it runs.
        timeout(Duration::from_secs(2), async {
            while peer.connected() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn cli_status_survives_a_partial_client_and_reports_oversized_responses() {
        let fixture = SocketFixture::new();
        let path = fixture.0.join("ipc.sock");
        let listener = bind_runtime_socket(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = UnixListener::from_std(listener).unwrap();
        let (sender, commands) = async_channel::bounded(MAX_CLIENTS);
        let server = tokio::spawn(serve(listener, sender));
        let mut slow = UnixStream::connect(&path).await.unwrap();
        slow.write_all(b"{").await.unwrap();

        let cli_path = path.clone();
        let cli =
            tokio::task::spawn_blocking(move || send(&cli_path, &Request::new(IpcCommand::Status)));
        let incoming = timeout(Duration::from_secs(2), commands.recv())
            .await
            .unwrap()
            .unwrap();
        incoming
            .dispatch(async |command, _| {
                assert_eq!(command, IpcCommand::Status);
                Response::ok("running")
            })
            .await;
        assert_eq!(cli.await.unwrap().unwrap(), Response::ok("running"));

        let cli = tokio::task::spawn_blocking(move || {
            run(crate::cli::Cli {
                socket: Some(path),
                command: crate::cli::Command::Status { json: false },
            })
        });
        let incoming = timeout(Duration::from_secs(2), commands.recv())
            .await
            .unwrap()
            .unwrap();
        incoming
            .dispatch(async |_, _| {
                Response::with_data(
                    "running",
                    serde_json::Value::String("x".repeat(MAX_RESPONSE_BYTES)),
                )
            })
            .await;
        assert_eq!(
            cli.await.unwrap().unwrap_err().to_string(),
            format!("IPC response exceeds the {MAX_RESPONSE_BYTES}-byte frame limit"),
        );
        assert!(commands.is_empty());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn dispatch_rejects_expired_unlock_even_with_a_live_peer_and_response_channel() {
        let (_client, server) = UnixStream::pair().unwrap();
        let peer = Arc::new(server.as_fd().try_clone_to_owned().unwrap());
        for (deadline, client_deadline_us) in [
            (Instant::now(), None),
            (Instant::now() + IPC_TIMEOUT, Some(glib::monotonic_time())),
        ] {
            let (respond_to, response) = async_channel::bounded(1);
            let incoming = IncomingRequest {
                request: Request::new(IpcCommand::Unlock),
                lifetime: RequestLifetime {
                    respond_to,
                    deadline,
                    client_deadline_us,
                    peer: Arc::downgrade(&peer),
                },
            };
            assert!(!incoming.lifetime.respond_to.is_closed() && peer_is_connected(&peer));
            incoming
                .dispatch(async |_, _| panic!("expired request reached the command handler"))
                .await;
            assert!(response.recv().await.is_err());
        }
    }

    #[tokio::test]
    async fn client_deadline_can_expire_before_server_acceptance() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (sender, commands) = async_channel::bounded(1);
        let wire = WireRequest {
            request: Request::new(IpcCommand::Unlock),
            deadline_monotonic_us: Some(glib::monotonic_time()),
        };
        let request = encode_frame(&wire, MAX_REQUEST_BYTES).unwrap().unwrap();
        client.write_all(&request).await.unwrap();
        let err = handle_connection(server, sender, Instant::now() + IPC_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "IPC exchange timed out");
        assert!(commands.is_empty());
    }

    #[tokio::test]
    async fn legacy_unlock_dispatch_checks_whether_the_queued_peer_is_still_connected() {
        for abandoned in [true, false] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let (sender, commands) = async_channel::bounded(1);
            let request = encode_frame(&Request::new(IpcCommand::Unlock), MAX_REQUEST_BYTES)
                .unwrap()
                .unwrap();
            client.write_all(&request).await.unwrap();
            client.shutdown().await.unwrap();
            let deadline = Instant::now() + IPC_TIMEOUT;
            let exchange = tokio::spawn(handle_connection(server, sender, deadline));
            let incoming = timeout_at(deadline, commands.recv())
                .await
                .unwrap()
                .unwrap();
            let client = if abandoned {
                drop(client);
                None
            } else {
                Some(client)
            };

            assert!(!incoming.lifetime.respond_to.is_closed());
            let mut dispatched = false;
            incoming
                .dispatch(async |command, _| {
                    assert_eq!(command, IpcCommand::Unlock);
                    dispatched = true;
                    Response::ok("fake handler")
                })
                .await;
            assert_eq!(dispatched, !abandoned);
            if let Some(mut client) = client {
                let reply = read_frame(&mut client, MAX_RESPONSE_BYTES).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<Response>(&reply).unwrap(),
                    Response::ok("fake handler")
                );
                assert!(exchange.await.unwrap().is_ok());
            } else {
                assert!(exchange.await.unwrap().is_err());
            }
        }
    }

    #[tokio::test]
    async fn exchange_deadline_also_covers_a_blocked_response_write() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let buffer_size: libc::c_int = 4096;
        // SAFETY: the socket fd and the buffer passed to setsockopt are valid.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    server.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    std::ptr::from_ref(&buffer_size).cast(),
                    std::mem::size_of_val(&buffer_size) as libc::socklen_t,
                )
            },
            0
        );
        let (sender, commands) = async_channel::bounded(1);
        let deadline = Instant::now() + Duration::from_millis(250);
        let exchange = tokio::spawn(handle_connection(server, sender, deadline));
        let request = encode_frame(&Request::new(IpcCommand::Status), MAX_REQUEST_BYTES)
            .unwrap()
            .unwrap();
        client.write_all(&request).await.unwrap();
        let incoming = timeout_at(deadline, commands.recv())
            .await
            .unwrap()
            .unwrap();
        incoming
            .lifetime
            .respond_to
            .try_send(Response::ok("x".repeat(64 * 1024)))
            .unwrap();

        // Observe that writing began, then leave the rest unread until the deadline.
        let mut start = [0];
        timeout_at(deadline, client.read_exact(&mut start))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(start, *b"{");
        let error = exchange.await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "IPC exchange timed out");
    }

    #[tokio::test]
    async fn read_progress_does_not_extend_the_exchange_deadline() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (sender, commands) = async_channel::bounded(1);
        let deadline = Instant::now() + Duration::from_millis(150);
        client.write_all(b"{").await.unwrap();
        let exchange = tokio::spawn(handle_connection(server, sender, deadline));
        let error = timeout(Duration::from_secs(1), async {
            while !exchange.is_finished() {
                sleep(Duration::from_millis(10)).await;
                if client.write_all(b" ").await.is_err() {
                    break;
                }
            }
            exchange.await.unwrap().unwrap_err()
        })
        .await
        .unwrap();
        assert_eq!(error.to_string(), "IPC exchange timed out");
        assert!(commands.is_empty());
    }

    #[test]
    fn request_round_trips_as_json() {
        let request = Request::new(IpcCommand::Osd {
            monitor: MonitorTarget::Named("DP-2".into()),
            kind: OsdKind::Volume,
            value: Some(72),
            timeout_ms: 900,
        });
        let encoded = serde_json::to_string(&request).unwrap();
        let decoded: Request = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn lock_and_unlock_round_trip_as_json() {
        for command in [IpcCommand::Lock, IpcCommand::Unlock] {
            let request = Request::new(command.clone());
            let encoded = serde_json::to_string(&request).unwrap();
            let decoded: Request = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, request);
        }
    }

    #[test]
    fn notification_inhibit_round_trips_as_json() {
        for duration_ms in [None, Some(6_000_000)] {
            let request = Request::new(IpcCommand::Inhibit { duration_ms });
            let encoded = serde_json::to_string(&request).unwrap();
            let decoded: Request = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, request);
        }
    }

    #[tokio::test]
    async fn accepts_a_connection_from_its_own_uid() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(b);
        assert!(verify_peer_is_this_user(&a).is_ok());
    }

    #[test]
    fn parses_monitor_targets() {
        assert_eq!(MonitorTarget::parse("all").unwrap(), MonitorTarget::All);
        assert_eq!(
            MonitorTarget::parse("DP-1").unwrap(),
            MonitorTarget::Named("DP-1".into())
        );
    }
}
