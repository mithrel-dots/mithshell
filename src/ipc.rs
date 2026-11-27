use std::{
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use async_channel::Sender;
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    runtime::Builder,
    task::JoinSet,
    time::{Instant, sleep, timeout, timeout_at},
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
    pub request: Request,
    pub respond_to: Sender<Response>,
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
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            timeout(IPC_TIMEOUT, async {
                let mut stream = UnixStream::connect(socket_path)
                    .await
                    .with_context(|| format!("failed to connect to {}", socket_path.display()))?;
                write_frame(&mut stream, request, MAX_REQUEST_BYTES)
                    .await
                    .context("failed to send IPC request")?;
                let line = read_frame(&mut stream, MAX_RESPONSE_BYTES)
                    .await
                    .context("failed to read IPC response")?;
                serde_json::from_slice(&line).context("failed to decode IPC response")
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

async fn write_frame(stream: &mut UnixStream, value: &impl Serialize, limit: usize) -> Result<()> {
    let mut data = serde_json::to_vec(value)?;
    ensure!(data.len() < limit, "IPC frame exceeds {limit} bytes");
    data.push(b'\n');
    stream.write_all(&data).await?;
    Ok(())
}

async fn handle_connection(
    mut stream: UnixStream,
    sender: Sender<IncomingRequest>,
    deadline: Instant,
) -> Result<()> {
    timeout_at(deadline, async {
        verify_peer_is_this_user(&stream).context("rejected IPC connection")?;
        let line = read_frame(&mut stream, MAX_REQUEST_BYTES)
            .await
            .context("failed to read IPC request")?;
        let request: Request =
            serde_json::from_slice(&line).context("failed to decode IPC request")?;
        let response = if request.version == PROTOCOL_VERSION {
            let (respond_to, responses) = async_channel::bounded(1);
            sender
                .send(IncomingRequest {
                    request,
                    respond_to,
                })
                .await
                .context("GTK command loop is not running")?;
            responses
                .recv()
                .await
                .context("GTK command loop did not answer")?
        } else {
            Response::error(format!(
                "unsupported protocol version {}; expected {PROTOCOL_VERSION}",
                request.version
            ))
        };
        write_frame(&mut stream, &response, MAX_RESPONSE_BYTES)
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

    // Serialize stale recovery and bind for cooperating starts without creating a lock file.
    let directory = fs::File::open(parent)?;
    directory
        .try_lock()
        .with_context(|| format!("failed to lock IPC directory {}", parent.display()))?;

    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() || metadata.uid() != uid {
                bail!("refusing to replace IPC path {}", path.display());
            }
            match probe_socket(path) {
                Ok(_) => bail!("another mithshell daemon is already running"),
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to probe IPC socket {}", path.display()));
                }
            }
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

fn probe_socket(path: &Path) -> io::Result<()> {
    // A full accept queue must not block startup or be mistaken for a stale socket.
    let address = std::os::unix::net::SocketAddr::from_pathname(path)?;
    let mut raw: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    raw.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = address
        .as_pathname()
        .expect("pathname address")
        .as_os_str()
        .as_bytes();
    for (byte, slot) in bytes.iter().zip(&mut raw.sun_path) {
        *slot = *byte as libc::c_char;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    // SAFETY: socket has no pointer arguments; a nonnegative result owns a new fd.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the address buffer is initialized and len includes its terminating NUL.
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            std::ptr::from_ref(&raw).cast(),
            len as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
fn verify_peer_is_this_user(stream: &impl AsRawFd) -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    verify_peer_uid(stream, unsafe { libc::geteuid() })
}

pub(crate) fn verify_peer_uid(stream: &impl AsRawFd, expected_uid: u32) -> Result<()> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let expected_len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let mut len = expected_len;
    // SAFETY: the socket fd is live and both output buffers are writable.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &mut len,
        )
    };
    if result != 0 {
        bail!("SO_PEERCRED failed: {}", std::io::Error::last_os_error());
    }
    if len != expected_len {
        bail!("SO_PEERCRED returned {len} bytes; expected {expected_len}");
    }
    if credentials.uid != expected_uid {
        bail!(
            "peer uid {} does not match effective uid {expected_uid}",
            credentials.uid
        );
    }
    Ok(())
}

pub fn socket_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    override_path.map_or_else(crate::config::default_socket_path, Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn partial_request_does_not_block_a_cli_exchange() {
        let fixture = SocketFixture::new();
        let path = fixture.0.join("ipc.sock");
        let listener = bind_runtime_socket(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = UnixListener::from_std(listener).unwrap();
        let (sender, commands) = async_channel::bounded(MAX_CLIENTS);
        let server = tokio::spawn(serve(listener, sender));
        let mut slow = UnixStream::connect(&path).await.unwrap();
        slow.write_all(b"{").await.unwrap();

        let cli =
            tokio::task::spawn_blocking(move || send(&path, &Request::new(IpcCommand::Status)));
        let incoming = timeout(Duration::from_secs(2), commands.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(incoming.request, Request::new(IpcCommand::Status));
        incoming
            .respond_to
            .try_send(Response::ok("running"))
            .unwrap();
        assert_eq!(cli.await.unwrap().unwrap(), Response::ok("running"));
        assert!(commands.is_empty());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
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
        write_frame(
            &mut client,
            &Request::new(IpcCommand::Status),
            MAX_REQUEST_BYTES,
        )
        .await
        .unwrap();
        let incoming = timeout_at(deadline, commands.recv())
            .await
            .unwrap()
            .unwrap();
        incoming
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

    #[test]
    fn accepts_a_connection_from_its_own_uid() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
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
