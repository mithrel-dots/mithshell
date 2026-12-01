//! systemd-logind integration for external session lock/unlock requests.

use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::{self, Read as _},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    process,
    rc::Rc,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use async_channel::{Receiver, Sender};
use gio::prelude::*;
use glib::variant::ToVariant;
use log::{debug, warn};

const LOGIN1_NAME: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";
const SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";

#[derive(Debug, Clone)]
pub enum LogindEvent {
    LockRequested,
    UnlockRequested(TrustedUnlock),
    PreparingForSleep(SleepDelay),
    Resumed,
    SleepInhibitor {
        error: Option<String>,
    },
    Connected {
        session_path: String,
        preparing_for_sleep: bool,
        authority_error: Option<String>,
    },
    Unavailable {
        message: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct UnlockTarget(Arc<Mutex<Target>>);

#[derive(Debug, Default)]
struct Target {
    peer: Option<Arc<CompositorPeer>>,
    bridge: Option<Arc<SessionAuthority>>,
    active: Option<SessionIdentity>,
    acquisition: Arc<()>,
    request: Arc<()>,
}

impl UnlockTarget {
    /// Bind before starting the listener, using the socket carrying the lock
    /// itself. A different transport revokes the old binding immediately.
    pub fn bind_wayland_socket(&self, socket: BorrowedFd<'_>) -> Result<()> {
        let peer = compositor_peer(socket);
        let mut target = self.0.lock().expect("unlock target poisoned");
        if let Some(peer) = &target.peer {
            peer.bound.store(false, Ordering::Release);
        }
        *target = Target::default();
        target.peer = Some(Arc::new(peer?));
        Ok(())
    }

    /// Pin the verified session for one native acquisition, if already known.
    pub fn begin(&self) {
        let mut target = self.0.lock().expect("unlock target poisoned");
        target.active = target
            .bridge
            .as_ref()
            .filter(|authority| authority.is_live())
            .map(|authority| authority.identity.clone());
        target.acquisition = Arc::new(());
        target.request = Arc::new(());
        if target.active.is_none() && target.peer.is_some() {
            warn!("logind recovery and LockedHint disabled for an unbound Wayland acquisition");
        }
    }

    /// Revoke queued grants while keeping the original acquisition's session.
    pub fn renew(&self) {
        self.0.lock().expect("unlock target poisoned").request = Arc::new(());
    }

    pub fn clear(&self) {
        let mut target = self.0.lock().expect("unlock target poisoned");
        target.active = None;
        target.request = Arc::new(());
    }

    fn grant(&self, authority: &Arc<SessionAuthority>) -> Option<TrustedUnlock> {
        let target = self.0.lock().expect("unlock target poisoned");
        if !Arc::ptr_eq(target.authority()?, authority) {
            return None;
        }
        Some(TrustedUnlock {
            authority: authority.clone(),
            lease: UnlockLease {
                request: Arc::downgrade(&target.request),
                deadline: Instant::now() + UNLOCK_WINDOW,
                validated: false,
            },
        })
    }

    pub fn locked_hint(&self, locked: bool) -> Option<LogindCommand> {
        let target = self.0.lock().expect("unlock target poisoned");
        let authority = target.authority()?;
        Some(LogindCommand {
            authority: authority.clone(),
            acquisition: Arc::downgrade(&target.acquisition),
            locked,
        })
    }
}

impl Target {
    fn authority(&self) -> Option<&Arc<SessionAuthority>> {
        self.bridge
            .as_ref()
            .filter(|authority| self.matches_session(&authority.identity) && authority.is_live())
    }

    fn matches_session(&self, identity: &SessionIdentity) -> bool {
        self.active.as_ref() == Some(identity)
    }
}

const UNLOCK_WINDOW: Duration = Duration::from_secs(5);
const VALIDATED_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct TrustedUnlock {
    authority: Arc<SessionAuthority>,
    lease: UnlockLease,
}

#[derive(Debug, Clone)]
struct UnlockLease {
    request: Weak<()>,
    deadline: Instant,
    validated: bool,
}

impl UnlockLease {
    fn is_current(&self, now: Instant) -> bool {
        now < self.deadline && self.request.strong_count() != 0
    }

    fn validated(&mut self, now: Instant) {
        self.deadline = self.deadline.min(now + VALIDATED_WINDOW);
        self.validated = true;
    }
}

impl TrustedUnlock {
    pub fn is_current(&self) -> bool {
        self.lease.is_current(Instant::now()) && self.authority.is_live()
    }

    pub(crate) fn is_validated(&self) -> bool {
        self.lease.validated && self.is_current()
    }

    /// Recheck the same owner and graphical session just before native use.
    /// Never extends the original signal's deadline.
    pub async fn revalidate(mut self) -> Option<Self> {
        if !self.is_current() {
            return None;
        }
        let authority = self.authority.clone();
        // GPUI does not run a GLib main context on its UI executor.
        let verified = gio::spawn_blocking(move || authority.revalidate_blocking())
            .await
            .unwrap_or(false);
        if !verified || !self.is_current() {
            return None;
        }
        self.lease.validated(Instant::now());
        Some(self)
    }
}

#[derive(Debug)]
struct CompositorPeer {
    pid: u32,
    uid: u32,
    process: OwnedFd,
    bound: AtomicBool,
}

impl CompositorPeer {
    fn is_alive(&self) -> bool {
        let mut status = libc::pollfd {
            fd: self.process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: status is one writable pollfd; this never waits.
        (unsafe { libc::poll(&mut status, 1, 0) }) == 0
    }

    fn session_environment(&self) -> Result<(String, Option<String>)> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        ensure!(self.is_alive(), "the Wayland peer process has exited");
        let mut bytes = Vec::new();
        File::open(format!("/proc/{}/environ", self.pid))
            .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
            .context("cannot read the Wayland peer environment")?;
        // A live kernel-pinned peer before and after the read rules out PID reuse.
        ensure!(self.is_alive(), "the Wayland peer process has exited");
        ensure!(
            bytes.len() as u64 <= LIMIT,
            "oversized Wayland peer environment"
        );
        parse_session_environment(&bytes)
    }
}

fn parse_session_environment(bytes: &[u8]) -> Result<(String, Option<String>)> {
    let variable = |key: &[u8]| -> Result<Option<String>> {
        let mut values = bytes
            .split(|&byte| byte == 0)
            .filter_map(|entry| entry.strip_prefix(key));
        let first = values.next();
        ensure!(
            values.next().is_none(),
            "ambiguous Wayland peer session environment"
        );
        first
            .map(|value| {
                let value = std::str::from_utf8(value)
                    .context("invalid Wayland peer session environment")?;
                ensure!(
                    !value.is_empty()
                        && value.len() <= 255
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                    "invalid Wayland peer session environment"
                );
                Ok(value.to_owned())
            })
            .transpose()
    };
    let id = variable(b"XDG_SESSION_ID=")?.context("Wayland peer has no XDG_SESSION_ID")?;
    ensure!(
        id != "auto" && id != "self" && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Wayland peer must name a concrete logind session"
    );
    Ok((id, variable(b"XDG_SEAT=")?))
}

fn compositor_peer(socket: BorrowedFd<'_>) -> Result<CompositorPeer> {
    let address = UnixStream::from(socket.try_clone_to_owned()?).peer_addr()?;
    // An inherited socketpair only identifies the process that created both
    // ends; its credentials are not proof of the compositor PID.
    ensure!(
        address.as_pathname().is_some(),
        "Wayland peer socket has no verifiable address"
    );
    let mut credentials: libc::ucred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of_val(&credentials) as libc::socklen_t;
    // SAFETY: both output buffers stay live for this getsockopt call.
    if unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("read Wayland peer credentials");
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        length as usize == std::mem::size_of_val(&credentials)
            && credentials.pid > 0
            && credentials.uid == uid,
        "unverified Wayland peer credentials"
    );
    let mut fd: libc::c_int = -1;
    let mut length = std::mem::size_of_val(&fd) as libc::socklen_t;
    // SAFETY: the kernel writes an owned, close-on-exec pidfd on success.
    if unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error())
            .context("pin the Wayland peer process (SO_PEERPIDFD)");
    }
    ensure!(fd >= 0, "invalid Wayland peer pidfd");
    // SAFETY: this descriptor was just created for us by getsockopt.
    let process = unsafe { OwnedFd::from_raw_fd(fd) };
    ensure!(
        length as usize == std::mem::size_of_val(&fd),
        "invalid Wayland peer pidfd"
    );
    let peer = CompositorPeer {
        pid: credentials.pid as u32,
        uid: credentials.uid,
        process,
        bound: AtomicBool::new(true),
    };
    ensure!(peer.is_alive(), "the Wayland peer process has exited");
    Ok(peer)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionIdentity {
    path: String,
    started: u64,
    from_peer_environment: bool,
}

#[derive(Debug)]
struct SessionAuthority {
    connection: gio::DBusConnection,
    owner: String,
    live: Arc<AtomicBool>,
    peer: Arc<CompositorPeer>,
    identity: SessionIdentity,
}

impl SessionAuthority {
    fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
            && self.peer.bound.load(Ordering::Acquire)
            && !self.connection.is_closed()
            && self.peer.is_alive()
    }

    fn revalidate_blocking(&self) -> bool {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| context.block_on(self.revalidate()))
            .unwrap_or(false)
    }

    async fn revalidate(&self) -> bool {
        if !self.is_live() {
            return false;
        }
        let identity = graphical_session(&self.connection, &self.owner, &self.peer).await;
        if !identity
            .as_ref()
            .is_ok_and(|identity| *identity == self.identity)
        {
            return false;
        }
        let current = self
            .connection
            .call_future(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                Some(&(LOGIN1_NAME,).to_variant()),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                AUTHORITY_TIMEOUT_MS,
            )
            .await;
        self.is_live()
            && current
                .ok()
                .and_then(|v| v.get::<(String,)>())
                .is_some_and(|(owner,)| owner == self.owner)
    }
}

/// One sleep cycle's delay FDs. A reconnect can rearm the same cycle, but
/// only confirmation or an observed resume may close any of its live FDs.
#[derive(Debug, Clone)]
pub struct SleepDelay(Arc<SleepConfirmation>);

#[derive(Debug)]
struct SleepConfirmation {
    fds: Mutex<Option<Vec<OwnedFd>>>,
    acknowledged: Sender<()>,
    confirmation: Receiver<()>,
}

impl Default for SleepDelay {
    fn default() -> Self {
        let (acknowledged, confirmation) = async_channel::bounded(1);
        Self(Arc::new(SleepConfirmation {
            fds: Mutex::new(Some(Vec::new())),
            acknowledged,
            confirmation,
        }))
    }
}

impl SleepDelay {
    fn add(&self, fd: OwnedFd) {
        if let Some(fds) = self
            .0
            .fds
            .lock()
            .expect("sleep delay mutex poisoned")
            .as_mut()
        {
            fds.push(fd);
        }
    }

    pub fn acknowledge_locked(&self) {
        self.0
            .fds
            .lock()
            .expect("sleep delay mutex poisoned")
            .take();
        self.0.acknowledged.close();
    }
}

#[derive(Default)]
struct SleepCycle {
    preparing: Option<bool>,
    delay: SleepDelay,
    armed: Option<Arc<(String, String)>>,
    observing: bool,
    uncertain: bool,
}

impl SleepCycle {
    fn lose_continuity(&mut self, target: &UnlockTarget, events: &Sender<LogindEvent>) {
        if std::mem::take(&mut self.observing) {
            self.preparing = None;
            target.renew();
            if !std::mem::replace(&mut self.uncertain, true) {
                let _ = events.try_send(LogindEvent::PreparingForSleep(self.delay.clone()));
            }
        }
    }

    fn blocks_unlock(&self) -> bool {
        self.uncertain || self.preparing == Some(true)
    }

    fn transition(&mut self, sleeping: bool) -> bool {
        let previous = self.preparing.replace(sleeping);
        if previous.unwrap_or(false) == sleeping {
            return false;
        }
        if !sleeping {
            self.end();
        }
        true
    }

    fn end(&mut self) {
        std::mem::take(&mut self.delay).acknowledge_locked();
        self.armed = None;
    }
}

#[derive(Debug, Clone)]
pub struct LogindCommand {
    authority: Arc<SessionAuthority>,
    acquisition: Weak<()>,
    locked: bool,
}

impl LogindCommand {
    fn is_current(&self, target: &UnlockTarget) -> bool {
        let target = target.0.lock().expect("unlock target poisoned");
        self.acquisition
            .ptr_eq(&Arc::downgrade(&target.acquisition))
            && self.authority.is_live()
            && target
                .bridge
                .as_ref()
                .is_some_and(|a| Arc::ptr_eq(a, &self.authority))
            && (!self.locked || target.matches_session(&self.authority.identity))
    }
}

/// First retry delay, and the unit the backoff doubles from.
const RETRY_BASE: Duration = Duration::from_secs(5);
/// Retry ceiling. Reached after ~6 failures, which on a machine without
/// logind at all is the difference between a line every 5s forever and a
/// handful of lines total.
const RETRY_MAX: Duration = Duration::from_secs(300);
/// Granularity of the retry wait, and therefore the worst-case delay that
/// shutdown pays while joining this thread.
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);
const AUTHORITY_TIMEOUT_MS: i32 = 750;

pub fn start_listener(
    events: Sender<LogindEvent>,
    target: UnlockTarget,
) -> (Sender<LogindCommand>, thread::JoinHandle<()>) {
    start_listener_at(events, target, None)
}

fn start_listener_at(
    events: Sender<LogindEvent>,
    target: UnlockTarget,
    address: Option<String>,
) -> (Sender<LogindCommand>, thread::JoinHandle<()>) {
    let (commands, command_receiver) = async_channel::unbounded();
    let handle = thread::spawn(move || {
        let mut backoff = RETRY_BASE;
        let mut last_failure: Option<String> = None;
        // The active delay belongs to the sleep cycle, not any D-Bus connection.
        let sleep = Rc::new(RefCell::new(SleepCycle::default()));
        while !command_receiver.is_closed() {
            let context = glib::MainContext::new();
            let result = context
                .with_thread_default(|| {
                    run_listener(
                        &context,
                        &events,
                        command_receiver.clone(),
                        &target,
                        &sleep,
                        address.as_deref(),
                    )
                })
                .context("failed to acquire a thread-default main context")
                .and_then(|listener| listener);
            if command_receiver.is_closed() {
                break;
            }
            target.0.lock().expect("unlock target poisoned").bridge = None;
            sleep.borrow_mut().lose_continuity(&target, &events);
            match result {
                // A clean disconnect should retry without the failure backoff.
                Ok(()) => {
                    backoff = RETRY_BASE;
                    last_failure = None;
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    if last_failure.as_deref() == Some(message.as_str()) {
                        debug!("logind lock listener still unavailable: {message}");
                    } else {
                        warn!("logind lock listener unavailable: {message}");
                        last_failure = Some(message.clone());
                    }
                    let _ = events.send_blocking(LogindEvent::Unavailable { message });
                    backoff = next_backoff(backoff);
                }
            }
            if !wait_before_retry(&command_receiver, backoff) {
                break;
            }
        }
    });
    (commands, handle)
}

fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(RETRY_MAX)
}

/// Sleeps in short slices so a shutdown that closes the command channel is
/// noticed within [`SHUTDOWN_POLL`] rather than after the full backoff.
/// Returns `false` if the listener should stop.
fn wait_before_retry(commands: &Receiver<LogindCommand>, delay: Duration) -> bool {
    let mut waited = Duration::ZERO;
    while waited < delay {
        if commands.is_closed() {
            return false;
        }
        let slice = SHUTDOWN_POLL.min(delay - waited);
        thread::sleep(slice);
        waited += slice;
    }
    !commands.is_closed()
}

fn run_listener(
    context: &glib::MainContext,
    events: &Sender<LogindEvent>,
    commands: Receiver<LogindCommand>,
    target: &UnlockTarget,
    sleep: &Rc<RefCell<SleepCycle>>,
    address: Option<&str>,
) -> Result<()> {
    let address = match address {
        Some(address) => address.into(),
        None => {
            gio::dbus_address_get_for_bus_sync(gio::BusType::System, None::<&gio::Cancellable>)?
        }
    };
    let connection = gio::DBusConnection::for_address_sync(
        &address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None::<&gio::DBusAuthObserver>,
        None::<&gio::Cancellable>,
    )
    .context("failed to connect to the system D-Bus")?;
    connection.set_exit_on_close(false);
    let owner = logind_owner(&connection)?;
    let valid = Arc::new(AtomicBool::new(true));
    let _revoke_on_exit = RevokeOnExit(valid.clone());
    let main_loop = glib::MainLoop::new(Some(context), false);
    let closed_loop = main_loop.clone();
    let closed_valid = valid.clone();
    let closed = connection.connect_closed(move |_, _, _| {
        closed_valid.store(false, Ordering::Release);
        closed_loop.quit();
    });
    let owner_loop = main_loop.clone();
    let owner_valid = valid.clone();
    let expected_owner = owner.clone();
    let owner_watch = connection.subscribe_to_signal(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        Some("/org/freedesktop/DBus"),
        Some(LOGIN1_NAME),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((_, old, _)) = signal.parameters.get::<(String, String, String)>()
                && old == expected_owner
            {
                owner_valid.store(false, Ordering::Release);
                owner_loop.quit();
            }
        },
    );
    let revocation = watch_revocation(&connection, &valid, &owner, None);
    let seen = Rc::new(Cell::new(false));
    let signal_seen = seen.clone();
    let manager = Manager {
        connection: connection.clone(),
        context: context.clone(),
        owner: owner.clone(),
        valid: valid.clone(),
        sleep: sleep.clone(),
        target: target.clone(),
        events: events.clone(),
        recovery: Rc::default(),
    };
    let sleep_manager = manager.clone();
    let sleep_watch = connection.subscribe_to_signal(
        Some(&owner),
        Some(MANAGER_INTERFACE),
        Some("PrepareForSleep"),
        Some(MANAGER_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((sleeping,)) = signal.parameters.get::<(bool,)>()
                && sleep_manager.valid.load(Ordering::Acquire)
            {
                signal_seen.set(true);
                sleep_manager.update_sleep(sleeping);
            }
        },
    );
    sleep.borrow_mut().observing = true;
    ensure!(
        logind_owner(&connection)? == owner && valid.load(Ordering::Acquire),
        "logind was replaced during setup"
    );
    if sleep.borrow().preparing.is_none() {
        manager.arm(&mut sleep.borrow_mut());
    }
    // Dispatch signals in wire order while waiting. A snapshot must never
    // overwrite a transition that has already arrived on this connection.
    let reply = context.block_on(connection.call_future(
        Some(&owner),
        MANAGER_PATH,
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(&(MANAGER_INTERFACE, "PreparingForSleep").to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        2_000,
    ))?;
    let snapshot = reply
        .get::<(glib::Variant,)>()
        .and_then(|(v,)| v.get::<bool>())
        .context("invalid PreparingForSleep property")?;
    ensure!(
        valid.load(Ordering::Acquire),
        "logind was replaced during setup"
    );
    if !seen.get() {
        manager.update_sleep(snapshot);
    }
    let session_task = context.spawn_local(manager.clone().run_session());

    let command_loop = main_loop.clone();
    let command_target = target.clone();
    let commands_task = context.spawn_local(async move {
        while !commands.is_closed()
            && let Ok(command) = commands.recv().await
        {
            if command.is_current(&command_target)
                && command.authority.revalidate().await
                && command.is_current(&command_target)
            {
                let a = &command.authority;
                set_locked_hint(&a.connection, &a.owner, &a.identity.path, command.locked);
            }
        }
        command_loop.quit();
    });
    main_loop.run();
    valid.store(false, Ordering::Release);
    commands_task.abort();
    session_task.abort();
    manager.cancel_recovery();
    connection.disconnect(closed);
    drop((sleep_watch, owner_watch, revocation));
    let _ = events.try_send(LogindEvent::Unavailable {
        message: "logind manager continuity lost".into(),
    });
    Ok(())
}

struct RevokeOnExit(Arc<AtomicBool>);

impl Drop for RevokeOnExit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct RevocationFilter(gio::DBusConnection, Option<gio::FilterId>);

impl Drop for RevocationFilter {
    fn drop(&mut self) {
        if let Some(filter) = self.1.take() {
            self.0.remove_filter(filter);
        }
    }
}

fn watch_revocation(
    connection: &gio::DBusConnection,
    valid: &Arc<AtomicBool>,
    owner: &str,
    session_path: Option<String>,
) -> RevocationFilter {
    let valid = valid.clone();
    let owner = owner.to_owned();
    // Revoke on the D-Bus I/O thread, before main-context signal dispatch.
    let filter = connection.add_filter(move |_, message, incoming| {
        if incoming && message.message_type() == gio::DBusMessageType::Signal {
            let sender = message.sender();
            let interface = message.interface();
            let path = message.path();
            let member = message.member();
            let revoked = match (
                sender.as_deref(),
                interface.as_deref(),
                path.as_deref(),
                member.as_deref(),
            ) {
                (
                    Some("org.freedesktop.DBus"),
                    Some("org.freedesktop.DBus"),
                    Some("/org/freedesktop/DBus"),
                    Some("NameOwnerChanged"),
                ) => message
                    .body()
                    .and_then(|body| body.get::<(String, String, String)>())
                    .is_some_and(|(name, old, _)| name == LOGIN1_NAME && old == owner),
                (
                    Some(sender),
                    Some(MANAGER_INTERFACE),
                    Some(MANAGER_PATH),
                    Some("SessionRemoved"),
                ) if sender == owner => message
                    .body()
                    .and_then(|body| body.get::<(String, glib::variant::ObjectPath)>())
                    .is_some_and(|(_, path)| Some(path.as_str()) == session_path.as_deref()),
                _ => false,
            };
            if revoked {
                valid.store(false, Ordering::Release);
            }
        }
        Some(message.clone())
    });
    RevocationFilter(connection.clone(), Some(filter))
}

#[derive(Clone)]
struct Manager {
    connection: gio::DBusConnection,
    context: glib::MainContext,
    owner: String,
    valid: Arc<AtomicBool>,
    sleep: Rc<RefCell<SleepCycle>>,
    target: UnlockTarget,
    events: Sender<LogindEvent>,
    recovery: Rc<RefCell<Option<glib::JoinHandle<()>>>>,
}

struct SessionWatch {
    path: Option<String>,
    error: Option<String>,
    retry: bool,
    removed: Receiver<()>,
    _removed_tx: Sender<()>,
    _signals: Option<gio::SignalSubscription>,
    _removed_watch: Option<gio::SignalSubscription>,
    _filter: RevocationFilter,
    _revoke: RevokeOnExit,
}

impl Manager {
    fn update_sleep(&self, sleeping: bool) {
        self.cancel_recovery();
        let mut cycle = self.sleep.borrow_mut();
        if cycle.uncertain {
            cycle.preparing = Some(sleeping);
            if !sleeping {
                let confirmation = cycle.delay.0.confirmation.clone();
                let manager = self.clone();
                *self.recovery.borrow_mut() = Some(self.context.spawn_local(async move {
                    let _ = confirmation.recv().await;
                    if manager.valid.load(Ordering::Acquire) {
                        let mut cycle = manager.sleep.borrow_mut();
                        if cycle.uncertain && cycle.preparing == Some(false) {
                            cycle.uncertain = false;
                            cycle.end();
                            manager.resume(&mut cycle);
                        }
                    }
                }));
            }
        } else if cycle.transition(sleeping) {
            if sleeping {
                self.target.renew();
                let _ = self
                    .events
                    .try_send(LogindEvent::PreparingForSleep(cycle.delay.clone()));
            } else {
                self.resume(&mut cycle);
            }
        }
    }

    fn resume(&self, cycle: &mut SleepCycle) {
        self.target.renew();
        let _ = self.events.try_send(LogindEvent::Resumed);
        self.arm(cycle);
    }

    fn arm(&self, cycle: &mut SleepCycle) {
        let source = (self.connection.guid().to_string(), self.owner.clone());
        if cycle.armed.as_deref() == Some(&source) {
            return;
        }
        let source = Arc::new(source);
        let armed = Arc::downgrade(&source);
        cycle.armed = Some(source);
        let delay = cycle.delay.clone();
        let connection = self.connection.clone();
        let owner = self.owner.clone();
        let valid = self.valid.clone();
        let events = self.events.clone();
        // A late reply belongs to the requested cycle, even across owner loss.
        gio::spawn_blocking(move || {
            let error = match inhibit_sleep(&connection, &owner) {
                Ok(fd) => {
                    delay.add(fd);
                    None
                }
                Err(error) => Some(format!("{error:#}")),
            };
            if armed.strong_count() != 0 && valid.load(Ordering::Acquire) {
                if let Some(error) = &error {
                    warn!("cannot delay sleep: {error}");
                }
                let _ = events.try_send(LogindEvent::SleepInhibitor { error });
            }
        });
    }

    fn cancel_recovery(&self) {
        if let Some(task) = self.recovery.borrow_mut().take() {
            task.abort();
        }
    }

    async fn run_session(self) {
        loop {
            let watch = self.watch_session().await;
            if !self.valid.load(Ordering::Acquire) {
                break;
            }
            if let Some(session_path) = watch.path.clone() {
                let _ = self.events.try_send(LogindEvent::Connected {
                    session_path,
                    preparing_for_sleep: self.sleep.borrow().blocks_unlock(),
                    authority_error: watch.error.clone(),
                });
            } else {
                let _ = self.events.try_send(LogindEvent::Unavailable {
                    message: watch
                        .error
                        .clone()
                        .unwrap_or_else(|| "no logind session".into()),
                });
            }
            let removed = if watch.retry {
                matches!(
                    futures_util::future::select(
                        Box::pin(watch.removed.recv()),
                        glib::timeout_future(RETRY_BASE),
                    )
                    .await,
                    futures_util::future::Either::Left(_)
                )
            } else {
                let _ = watch.removed.recv().await;
                true
            };
            self.target.0.lock().expect("unlock target poisoned").bridge = None;
            drop(watch);
            if removed {
                let _ = self.events.try_send(LogindEvent::Unavailable {
                    message: "logind session changed; resolving session authority".into(),
                });
            }
        }
    }

    async fn watch_session(&self) -> SessionWatch {
        let peer = self
            .target
            .0
            .lock()
            .expect("unlock target poisoned")
            .peer
            .clone();
        let identity = match peer.as_ref() {
            Some(peer) => graphical_session(&self.connection, &self.owner, peer).await,
            None => Err(anyhow::anyhow!("no verified compositor transport")),
        };
        let path = match &identity {
            Ok(identity) => Some(identity.path.clone()),
            Err(_) => {
                let connection = self.connection.clone();
                let owner = self.owner.clone();
                gio::spawn_blocking(move || resolve_lock_only_session(&connection, &owner).ok())
                    .await
                    .unwrap_or(None)
            }
        };
        let retry = path.is_none() || (peer.is_some() && identity.is_err());
        let mut error = identity.as_ref().err().map(|error| format!("{error:#}"));
        let valid = Arc::new(AtomicBool::new(self.valid.load(Ordering::Acquire)));
        let authority = identity.ok().zip(peer).map(|(identity, peer)| {
            Arc::new(SessionAuthority {
                connection: self.connection.clone(),
                owner: self.owner.clone(),
                live: valid.clone(),
                peer,
                identity,
            })
        });
        let filter = watch_revocation(&self.connection, &valid, &self.owner, path.clone());
        let (removed_tx, removed) = async_channel::bounded(1);
        let removed_watch = path.as_ref().map(|path| {
            let path = path.clone();
            let valid = valid.clone();
            let removed_tx = removed_tx.clone();
            self.connection.subscribe_to_signal(
                Some(&self.owner),
                Some(MANAGER_INTERFACE),
                Some("SessionRemoved"),
                Some(MANAGER_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if signal
                        .parameters
                        .get::<(String, glib::variant::ObjectPath)>()
                        .is_some_and(|(_, removed)| removed.as_str() == path)
                    {
                        valid.store(false, Ordering::Release);
                        removed_tx.close();
                    }
                },
            )
        });
        let signals = path.as_ref().map(|path| {
            let manager = self.clone();
            let valid = valid.clone();
            let authority = authority.clone();
            self.connection.subscribe_to_signal(
                Some(&self.owner),
                Some(SESSION_INTERFACE),
                None,
                Some(path),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if !valid.load(Ordering::Acquire)
                        || !manager.valid.load(Ordering::Acquire)
                        || signal.parameters.get::<()>().is_none()
                    {
                        return;
                    }
                    match signal.signal_name {
                        "Lock" => {
                            manager.target.renew();
                            let _ = manager.events.try_send(LogindEvent::LockRequested);
                        }
                        "Unlock" if !manager.sleep.borrow().blocks_unlock() => {
                            if let Some(grant) =
                                authority.as_ref().and_then(|a| manager.target.grant(a))
                            {
                                let events = manager.events.clone();
                                gio::spawn_blocking(move || {
                                    if grant.authority.revalidate_blocking() && grant.is_current() {
                                        let _ =
                                            events.try_send(LogindEvent::UnlockRequested(grant));
                                    }
                                });
                            }
                        }
                        _ => {}
                    }
                },
            )
        });
        {
            let mut state = self.target.0.lock().expect("unlock target poisoned");
            state.bridge =
                authority.filter(|a| state.peer.as_ref().is_some_and(|p| Arc::ptr_eq(p, &a.peer)));
            if let (Some(active), Some(bridge)) = (&state.active, &state.bridge)
                && *active != bridge.identity
            {
                error = Some(
                    "verified logind session differs from the active Wayland lock's session".into(),
                );
            }
        }
        SessionWatch {
            path,
            error,
            retry,
            removed,
            _removed_tx: removed_tx,
            _signals: signals,
            _removed_watch: removed_watch,
            _filter: filter,
            _revoke: RevokeOnExit(valid),
        }
    }
}

#[cfg(test)]
#[path = "logind/continuity_test.rs"]
mod continuity_test;

fn logind_owner(connection: &gio::DBusConnection) -> Result<String> {
    let reply = connection.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetNameOwner",
        Some(&(LOGIN1_NAME,).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        2_000,
        None::<&gio::Cancellable>,
    )?;
    let (owner,) = reply.get::<(String,)>().context("missing logind owner")?;
    ensure!(gio::dbus_is_unique_name(&owner), "invalid logind owner");
    Ok(owner)
}

fn inhibit_sleep(connection: &gio::DBusConnection, owner: &str) -> Result<OwnedFd> {
    let (reply, fds) = connection
        .call_with_unix_fd_list_sync(
            Some(owner),
            MANAGER_PATH,
            MANAGER_INTERFACE,
            "Inhibit",
            Some(
                &(
                    "sleep",
                    "mithshell",
                    "Wait for compositor session lock",
                    "delay",
                )
                    .to_variant(),
            ),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            2_000,
            None::<&gio::UnixFDList>,
            None::<&gio::Cancellable>,
        )
        .context("logind sleep delay inhibitor unavailable")?;
    let (handle,) = reply
        .get::<(glib::variant::Handle,)>()
        .context("invalid sleep inhibitor handle")?;
    let fd = fds.context("missing sleep inhibitor FD")?.get(handle.0)?;
    Ok(fd)
}

async fn graphical_session(
    connection: &gio::DBusConnection,
    owner: &str,
    peer: &CompositorPeer,
) -> Result<SessionIdentity> {
    ensure!(peer.is_alive(), "the Wayland peer process has exited");
    let lookup = |pid: u32| {
        connection.call_future(
            Some(owner),
            MANAGER_PATH,
            MANAGER_INTERFACE,
            "GetSessionByPID",
            Some(&(pid,).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            AUTHORITY_TIMEOUT_MS,
        )
    };
    let (compositor, daemon) = futures_util::join!(lookup(peer.pid), lookup(process::id()));
    let no_pid_session = |error: &glib::Error| {
        gio::DBusError::remote_error(error).as_deref()
            == Some("org.freedesktop.login1.NoSessionForPID")
    };
    let (path, environment) = match compositor {
        Err(error) if no_pid_session(&error) => {
            let environment = peer.session_environment()?;
            let reply = connection
                .call_future(
                    Some(owner),
                    MANAGER_PATH,
                    MANAGER_INTERFACE,
                    "GetSession",
                    Some(&(environment.0.as_str(),).to_variant()),
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    AUTHORITY_TIMEOUT_MS,
                )
                .await
                .context("logind cannot resolve the Wayland peer's XDG_SESSION_ID")?;
            (session_path_from_reply(reply)?, Some(environment))
        }
        result => (
            session_path_from_reply(result.context("logind cannot map the compositor PID")?)?,
            None,
        ),
    };
    match daemon {
        Err(error) if environment.is_some() && no_pid_session(&error) => {}
        result => ensure!(
            path == session_path_from_reply(result.context("logind cannot map the shell PID")?)?,
            "shell and compositor belong to different logind sessions"
        ),
    }
    let reply = connection
        .call_future(
            Some(owner),
            &path,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&(SESSION_INTERFACE,).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            AUTHORITY_TIMEOUT_MS,
        )
        .await
        .context("logind cannot describe the graphical session")?;
    let (properties,) = reply
        .get::<(std::collections::HashMap<String, glib::Variant>,)>()
        .context("invalid logind session properties")?;
    ensure!(
        properties.get("Type").and_then(glib::Variant::str) == Some("wayland")
            && properties
                .get("Remote")
                .and_then(glib::Variant::get::<bool>)
                == Some(false),
        "the compositor does not belong to a local Wayland logind session"
    );
    if let Some((id, seat)) = &environment {
        let property = |name| properties.get(name).and_then(glib::Variant::str);
        ensure!(
            property("Id") == Some(id.as_str())
                && property("Class") == Some("user")
                && matches!(property("State"), Some("active" | "online")),
            "the Wayland peer's XDG_SESSION_ID does not identify a live user session"
        );
        ensure!(
            properties
                .get("User")
                .and_then(glib::Variant::get::<(u32, glib::variant::ObjectPath)>)
                .is_some_and(|(uid, _)| uid == peer.uid),
            "logind session UID differs from the verified Wayland peer UID"
        );
        ensure!(
            seat.as_ref().is_none_or(|seat| properties
                .get("Seat")
                .and_then(glib::Variant::get::<(String, glib::variant::ObjectPath)>)
                .is_some_and(|(name, _)| name == *seat)),
            "logind session seat differs from the Wayland peer's XDG_SEAT"
        );
    }
    let started = properties
        .get("TimestampMonotonic")
        .and_then(glib::Variant::get::<u64>)
        .filter(|time| *time != 0)
        .context("logind session has no stable creation timestamp")?;
    ensure!(peer.is_alive(), "the Wayland peer process has exited");
    Ok(SessionIdentity {
        path,
        started,
        from_peer_environment: environment.is_some(),
    })
}

fn resolve_lock_only_session(connection: &gio::DBusConnection, owner: &str) -> Result<String> {
    let pid_parameters = (process::id(),).to_variant();
    if let Ok(path) = call_session_lookup(connection, owner, "GetSessionByPID", &pid_parameters) {
        return Ok(path);
    }

    let auto_parameters = ("auto",).to_variant();
    if let Ok(path) = call_session_lookup(connection, owner, "GetSession", &auto_parameters) {
        return Ok(path);
    }

    let session_id = std::env::var("XDG_SESSION_ID")
        .context("logind could not resolve this process and XDG_SESSION_ID is unset")?;
    let parameters = (session_id.as_str(),).to_variant();
    call_session_lookup(connection, owner, "GetSession", &parameters)
        .context("logind could not resolve the current session")
}

fn call_session_lookup(
    connection: &gio::DBusConnection,
    owner: &str,
    method: &str,
    parameters: &glib::Variant,
) -> Result<String> {
    let reply = connection
        .call_sync(
            Some(owner),
            MANAGER_PATH,
            MANAGER_INTERFACE,
            method,
            Some(parameters),
            None,
            gio::DBusCallFlags::NONE,
            2_000,
            None::<&gio::Cancellable>,
        )
        .with_context(|| format!("logind {method} failed"))?;
    session_path_from_reply(reply)
}

fn session_path_from_reply(reply: glib::Variant) -> Result<String> {
    let (path,) = reply
        .get::<(glib::variant::ObjectPath,)>()
        .context("logind returned an invalid session object path")?;
    Ok(path.to_string())
}

fn set_locked_hint(
    connection: &gio::DBusConnection,
    owner: &str,
    session_path: &str,
    locked: bool,
) {
    // An advisory hint must not block delivery of sleep or owner revocation.
    connection.call(
        Some(owner),
        session_path,
        SESSION_INTERFACE,
        "SetLockedHint",
        Some(&(locked,).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        2_000,
        None::<&gio::Cancellable>,
        move |reply| {
            if let Err(error) = reply {
                warn!("failed to set logind LockedHint={locked}: {error}");
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_unlock_expires_and_revalidation_never_extends_its_deadline() {
        let target = UnlockTarget::default();
        let now = Instant::now();
        let deadline = now + UNLOCK_WINDOW;
        let mut lease = UnlockLease {
            request: Arc::downgrade(&target.0.lock().unwrap().request),
            deadline,
            validated: false,
        };
        assert!(lease.is_current(now));
        assert!(!lease.is_current(deadline));
        lease.validated(deadline - Duration::from_millis(1));
        assert_eq!(lease.deadline, deadline);
        assert!(lease.validated);
        target.renew();
        assert!(!lease.is_current(now));
    }

    #[test]
    fn active_lock_cannot_follow_a_replacement_session_with_the_same_path() {
        let original = SessionIdentity {
            path: "/session/a".into(),
            started: 1,
            from_peer_environment: false,
        };
        let target = UnlockTarget::default();
        target.0.lock().unwrap().active = Some(original.clone());
        target.renew();
        let state = target.0.lock().unwrap();
        assert!(state.matches_session(&original));
        assert!(!state.matches_session(&SessionIdentity {
            started: 2,
            ..original.clone()
        }));
        assert!(!state.matches_session(&SessionIdentity {
            path: "/session/b".into(),
            ..original
        }));
        drop(state);
        target.clear();
        assert!(target.0.lock().unwrap().active.is_none());
    }

    #[test]
    fn peer_environment_requires_a_concrete_unambiguous_session() {
        assert_eq!(
            parse_session_environment(b"OTHER=\xff\0XDG_SESSION_ID=c3\0XDG_SEAT=seat0\0").unwrap(),
            ("c3".into(), Some("seat0".into()))
        );
        assert_eq!(
            parse_session_environment(b"XDG_SESSION_ID=3\0").unwrap(),
            ("3".into(), None)
        );
        for invalid in [
            &b""[..],
            b"XDG_SESSION_ID=auto\0",
            b"XDG_SESSION_ID=self\0",
            b"XDG_SESSION_ID=../3\0",
            b"XDG_SESSION_ID=3\0XDG_SESSION_ID=4\0",
            b"XDG_SESSION_ID=3\0XDG_SEAT=\xff\0",
        ] {
            assert!(parse_session_environment(invalid).is_err());
        }
    }

    #[test]
    fn anonymous_local_socket_cannot_supply_compositor_identity() {
        use std::os::fd::AsFd;
        let (socket, _peer) = UnixStream::pair().unwrap();
        assert!(compositor_peer(socket.as_fd()).is_err());
    }

    #[test]
    fn named_local_transport_supplies_a_kernel_pinned_peer() {
        use std::{
            os::{fd::AsFd, unix::net::UnixListener},
            path::PathBuf,
        };

        struct SocketPath(PathBuf);
        impl Drop for SocketPath {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!("mithshell-peer-{}.sock", process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let path = SocketPath(path);
        let socket = UnixStream::connect(&path.0).unwrap();
        let (_accepted, _) = listener.accept().unwrap();
        match compositor_peer(socket.as_fd()) {
            Ok(peer) => {
                assert_eq!(peer.pid, process::id());
                assert!(peer.is_alive());
            }
            Err(error) => {
                assert!(
                    error.chain().any(|source| {
                        source
                            .downcast_ref::<io::Error>()
                            .is_some_and(|error| error.raw_os_error() == Some(libc::ENOPROTOOPT))
                    }),
                    "{error:#}"
                );
            }
        }
    }

    #[test]
    fn sleep_cycle_survives_listener_drop_and_stale_ack_cannot_release_replacement() {
        let pair = || {
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            b.set_nonblocking(true).unwrap();
            (OwnedFd::from(a), b)
        };
        use std::io::{ErrorKind, Read};
        // A parallel test's fork+exec can briefly hold a copy of the write end, so EOF
        // may trail the close; a real leak never reaches EOF and still fails.
        let eof = |peer: &mut std::os::unix::net::UnixStream| {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                match peer.read(&mut [0]) {
                    Err(e)
                        if e.kind() == ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    result => break result.unwrap(),
                }
            }
        };
        let (fd, mut first) = pair();
        let mut cycle = SleepCycle::default();
        cycle.delay.add(fd);
        let old = cycle.delay.clone();
        assert!(cycle.transition(true));
        let listener = Rc::new(RefCell::new(cycle));
        let lifecycle = listener.clone();
        drop(listener);
        assert_eq!(
            first.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        let mut cycle = lifecycle.borrow_mut();
        assert!(!cycle.transition(true));
        let (fd, mut rearmed) = pair();
        cycle.delay.add(fd);
        assert_eq!(
            first.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(
            rearmed.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(cycle.transition(false));
        assert_eq!(eof(&mut first), 0);
        assert_eq!(eof(&mut rearmed), 0);
        let (fd, mut next) = pair();
        cycle.delay.add(fd);
        assert!(cycle.transition(true));
        old.acknowledge_locked();
        assert_eq!(
            next.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        cycle.delay.acknowledge_locked();
        assert_eq!(eof(&mut next), 0);
        let (fd, mut late) = pair();
        cycle.delay.add(fd);
        assert_eq!(eof(&mut late), 0);
    }

    #[test]
    fn backoff_doubles_up_to_the_ceiling_and_stays_there() {
        assert_eq!(next_backoff(RETRY_BASE), RETRY_BASE * 2);
        assert_eq!(next_backoff(RETRY_MAX), RETRY_MAX);
        assert_eq!(next_backoff(RETRY_MAX / 2 + RETRY_BASE), RETRY_MAX);

        let mut delay = RETRY_BASE;
        for _ in 0..64 {
            delay = next_backoff(delay);
        }
        assert_eq!(delay, RETRY_MAX);
    }

    #[test]
    fn retry_wait_gives_up_immediately_once_the_command_channel_closes() {
        let (commands, receiver) = async_channel::unbounded::<LogindCommand>();
        commands.close();

        let started = std::time::Instant::now();
        assert!(!wait_before_retry(&receiver, RETRY_MAX));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn retry_wait_sleeps_through_a_short_delay_while_the_channel_is_open() {
        let (commands, receiver) = async_channel::unbounded::<LogindCommand>();

        let started = std::time::Instant::now();
        assert!(wait_before_retry(&receiver, Duration::from_millis(60)));
        assert!(started.elapsed() >= Duration::from_millis(50));
        drop(commands);
    }
}
