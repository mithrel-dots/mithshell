use super::*;
use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
    sync::mpsc,
};

const FIRST: &str = "/org/freedesktop/login1/session/first";
const SECOND: &str = "/org/freedesktop/login1/session/second";
const XML: &str = r#"<node><interface name="org.freedesktop.login1.Manager">
  <method name="GetSessionByPID"><arg type="u" direction="in"/><arg type="o" direction="out"/></method>
  <method name="Inhibit"><arg type="s" direction="in"/><arg type="s" direction="in"/>
    <arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="h" direction="out"/></method>
  <property name="PreparingForSleep" type="b" access="read"/>
  <signal name="SessionRemoved"><arg type="s"/><arg type="o"/></signal>
  <signal name="PrepareForSleep"><arg type="b"/></signal>
</interface></node>"#;

struct PrivateBus(Child);

impl PrivateBus {
    fn new() -> (Self, String) {
        let mut bus = Self(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("start private dbus-daemon"),
        );
        let mut address = String::new();
        BufReader::new(bus.0.stdout.as_mut().unwrap())
            .read_line(&mut address)
            .unwrap();
        assert!(address.starts_with("unix:"));
        (bus, address.trim().to_owned())
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct LoginState {
    path: Mutex<String>,
    sleeping: AtomicBool,
    readers: Mutex<Vec<UnixStream>>,
    session_gate: Option<ReplyGate>,
    inhibitor_gate: Option<ReplyGate>,
}

struct ReplyGate {
    pending: mpsc::Sender<()>,
    release: Receiver<()>,
}

impl ReplyGate {
    fn new() -> (Self, mpsc::Receiver<()>, Sender<()>) {
        let (pending, arrived) = mpsc::channel();
        let (release, waiting) = async_channel::bounded(1);
        (
            Self {
                pending,
                release: waiting,
            },
            arrived,
            release,
        )
    }
}

struct PrivateLogin {
    connection: gio::DBusConnection,
    state: Arc<LoginState>,
    stop: Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl PrivateLogin {
    fn new(address: &str, path: &str) -> Self {
        Self::with_state(
            address,
            LoginState {
                path: Mutex::new(path.into()),
                ..Default::default()
            },
        )
    }

    fn with_state(address: &str, state: LoginState) -> Self {
        let state = Arc::new(state);
        let worker_state = state.clone();
        let address = address.to_owned();
        let (stop, exit) = async_channel::bounded::<()>(1);
        let (started, ready) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let context = glib::MainContext::new();
            context
                .with_thread_default(|| {
                    let connection = gio::DBusConnection::for_address_sync(
                        &address,
                        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                        None::<&gio::DBusAuthObserver>,
                        None::<&gio::Cancellable>,
                    )
                    .unwrap();
                    connection.set_exit_on_close(false);
                    let node = gio::DBusNodeInfo::for_xml(XML).unwrap();
                    let interface = node.lookup_interface(MANAGER_INTERFACE).unwrap();
                    let property_state = worker_state.clone();
                    let reply_context = context.clone();
                    let registration = connection
                        .register_object(MANAGER_PATH, &interface)
                        .property(move |_, _, _, _, property| {
                            assert_eq!(property, "PreparingForSleep");
                            property_state.sleeping.load(Ordering::Acquire).to_variant()
                        })
                        .method_call(move |_, _, _, _, method, _, invocation| {
                            let state = worker_state.clone();
                            let session = method == "GetSessionByPID";
                            let gate = match method {
                                "GetSessionByPID" => &worker_state.session_gate,
                                "Inhibit" => &worker_state.inhibitor_gate,
                                _ => {
                                    invocation.return_dbus_error(
                                        "org.freedesktop.login1.Error",
                                        "unexpected method",
                                    );
                                    return;
                                }
                            };
                            let reply = move || {
                                if session {
                                    let path = state.path.lock().unwrap();
                                    let path =
                                        glib::variant::ObjectPath::try_from(path.as_str()).unwrap();
                                    invocation.return_value(Some(&(path,).to_variant()));
                                } else {
                                    let (writer, reader) = UnixStream::pair().unwrap();
                                    reader.set_nonblocking(true).unwrap();
                                    state.readers.lock().unwrap().push(reader);
                                    let list = gio::UnixFDList::new();
                                    let handle =
                                        glib::variant::Handle(list.append(writer).unwrap());
                                    invocation.return_value_with_unix_fd_list(
                                        Some(&(handle,).to_variant()),
                                        Some(&list),
                                    );
                                }
                            };
                            if let Some(gate) = gate {
                                let _ = gate.pending.send(());
                                let release = gate.release.clone();
                                reply_context.spawn_local(async move {
                                    let _ = release.recv().await;
                                    reply();
                                });
                            } else {
                                reply();
                            }
                        })
                        .build()
                        .unwrap();
                    assert_eq!(
                        name_call(
                            &connection,
                            "RequestName",
                            &(LOGIN1_NAME, 4u32).to_variant()
                        ),
                        1
                    );
                    started.send(connection.clone()).unwrap();
                    context.block_on(exit.recv()).ok();
                    connection.unregister_object(registration).unwrap();
                })
                .unwrap();
        });
        let connection = ready
            .recv_timeout(Duration::from_secs(3))
            .expect("private login1 ready");
        Self {
            connection,
            state,
            stop,
            worker: Some(worker),
        }
    }

    fn replace_session(&self) {
        *self.state.path.lock().unwrap() = SECOND.into();
        let previous = glib::variant::ObjectPath::try_from(FIRST).unwrap();
        self.emit("SessionRemoved", &("first", previous).to_variant());
    }

    fn sleep(&self, preparing: bool) {
        self.state.sleeping.store(preparing, Ordering::Release);
        self.emit("PrepareForSleep", &(preparing,).to_variant());
    }

    fn emit(&self, name: &str, parameters: &glib::Variant) {
        self.connection
            .emit_signal(
                None,
                MANAGER_PATH,
                MANAGER_INTERFACE,
                name,
                Some(parameters),
            )
            .unwrap();
    }

    fn release_name(&self) {
        assert_eq!(
            name_call(
                &self.connection,
                "ReleaseName",
                &(LOGIN1_NAME,).to_variant()
            ),
            1
        );
    }

    /// The fake login1 drops its copy of the write end on a GDBus worker thread, so
    /// EOF can trail the product's own close; a leak never reaches EOF and still fails.
    fn delay_eventually_closed(&self, index: usize) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !self.delay_closed(index) {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn delay_closed(&self, index: usize) -> bool {
        match self.state.readers.lock().unwrap()[index].read(&mut [0]) {
            Ok(0) => true,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
            result => panic!("unexpected inhibitor read: {result:?}"),
        }
    }
}

impl Drop for PrivateLogin {
    fn drop(&mut self) {
        self.stop.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn name_call(connection: &gio::DBusConnection, method: &str, parameters: &glib::Variant) -> u32 {
    connection
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            Some(parameters),
            None,
            gio::DBusCallFlags::NONE,
            2_000,
            None::<&gio::Cancellable>,
        )
        .unwrap()
        .get::<(u32,)>()
        .unwrap()
        .0
}

struct Listener {
    events: Receiver<LogindEvent>,
    commands: Sender<LogindCommand>,
    worker: Option<thread::JoinHandle<()>>,
    inhibitors: Cell<usize>,
}

impl Listener {
    fn new(address: String) -> Self {
        let (send, events) = async_channel::unbounded();
        let (commands, worker) = start_listener_at(send, UnlockTarget::default(), Some(address));
        Self {
            events,
            commands,
            worker: Some(worker),
            inhibitors: Cell::new(0),
        }
    }

    fn until(
        &self,
        timeout: Duration,
        matches: impl Fn(&LogindEvent) -> bool,
    ) -> Option<LogindEvent> {
        let context = glib::MainContext::new();
        context.block_on(async {
            let matching = async {
                while let Ok(event) = self.events.recv().await {
                    if matches!(event, LogindEvent::SleepInhibitor { error: None }) {
                        self.inhibitors.set(self.inhibitors.get() + 1);
                    }
                    if matches(&event) {
                        return Some(event);
                    }
                }
                None
            };
            match futures_util::future::select(Box::pin(matching), glib::timeout_future(timeout))
                .await
            {
                futures_util::future::Either::Left((event, _)) => event,
                futures_util::future::Either::Right(_) => None,
            }
        })
    }

    fn connected(&self, expected: &str, preparing: bool, timeout: Duration) {
        self.until(timeout, |event| {
            matches!(event, LogindEvent::Connected {
            session_path, preparing_for_sleep, ..
        } if session_path == expected && *preparing_for_sleep == preparing)
        })
        .expect("expected private session/continuity state");
    }

    fn preparing(&self) -> SleepDelay {
        let Some(LogindEvent::PreparingForSleep(delay)) = self
            .until(Duration::from_secs(1), |event| {
                matches!(event, LogindEvent::PreparingForSleep(_))
            })
        else {
            panic!("sleep was missed during the private session/manager transition");
        };
        delay
    }

    fn inhibited(&self, count: usize) {
        if self.inhibitors.get() < count {
            self.until(Duration::from_secs(1), |_| self.inhibitors.get() >= count)
                .expect("private inhibitor acquired");
        }
    }

    fn resumed(&self, timeout: Duration) -> bool {
        self.until(timeout, |event| matches!(event, LogindEvent::Resumed))
            .is_some()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.commands.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn private_login1_session_replacement_keeps_observing_short_sleep_cycles() {
    let (_bus, address) = PrivateBus::new();
    let login = PrivateLogin::new(&address, FIRST);
    let listener = Listener::new(address);
    listener.connected(FIRST, false, Duration::from_secs(2));
    listener.inhibited(1);
    login.replace_session();
    login.sleep(true);
    login.sleep(false);
    let old_cycle = listener.preparing();
    assert!(listener.resumed(Duration::from_secs(2)));
    assert!(login.delay_eventually_closed(0));
    listener.inhibited(2);
    login.sleep(true);
    let current_cycle = listener.preparing();
    old_cycle.acknowledge_locked();
    assert!(!login.delay_closed(1));
    current_cycle.acknowledge_locked();
    assert!(login.delay_eventually_closed(1));
    login.sleep(false);
    assert!(listener.resumed(Duration::from_secs(2)));
}

#[test]
fn private_login1_manager_loss_needs_confirmation_before_awake_snapshot_can_resume() {
    let (_bus, address) = PrivateBus::new();
    let original = PrivateLogin::new(&address, FIRST);
    let listener = Listener::new(address.clone());
    listener.connected(FIRST, false, Duration::from_secs(2));
    listener.inhibited(1);
    original.release_name();
    let gap = listener.preparing();
    assert!(!original.delay_closed(0));
    let replacement = PrivateLogin::new(&address, SECOND);
    // Entire synthetic cycle occurred with no trusted manager subscription.
    replacement.sleep(true);
    replacement.sleep(false);
    listener.connected(SECOND, true, RETRY_BASE + Duration::from_secs(3));
    listener.inhibited(2);
    assert!(!listener.resumed(Duration::from_millis(150)));
    assert!(!original.delay_closed(0));
    gap.acknowledge_locked();
    assert!(listener.resumed(Duration::from_secs(2)));
    assert!(original.delay_eventually_closed(0));
    listener.inhibited(3);
    replacement.sleep(true);
    let ordinary = listener.preparing();
    gap.acknowledge_locked();
    assert!(!replacement.delay_closed(1));
    replacement.sleep(false);
    assert!(listener.resumed(Duration::from_secs(2)));
    assert!(replacement.delay_eventually_closed(1));
    ordinary.acknowledge_locked();
}

#[test]
fn private_login1_locks_during_initial_session_lookup() {
    for (startup_sleep, slow_inhibitor) in [(true, false), (false, false), (true, true)] {
        let (_bus, address) = PrivateBus::new();
        let (session_gate, session_pending, session_release) = ReplyGate::new();
        let (inhibitor_gate, inhibitor_pending, inhibitor_release) = ReplyGate::new();
        let login = PrivateLogin::with_state(
            &address,
            LoginState {
                path: Mutex::new(FIRST.into()),
                sleeping: AtomicBool::new(startup_sleep),
                session_gate: Some(session_gate),
                inhibitor_gate: slow_inhibitor.then_some(inhibitor_gate),
                ..Default::default()
            },
        );
        let listener = Listener::new(address);
        session_pending
            .recv_timeout(Duration::from_secs(1))
            .expect("initial session lookup pending");
        if slow_inhibitor {
            inhibitor_pending
                .recv_timeout(Duration::from_secs(1))
                .expect("inhibitor acquisition pending");
        } else if !startup_sleep {
            listener.inhibited(1);
            login.sleep(true);
        }

        let delay = listener.preparing();
        if !slow_inhibitor {
            listener.inhibited(1);
            assert!(!login.delay_closed(0));
        }
        delay.acknowledge_locked();
        if slow_inhibitor {
            inhibitor_release.close();
            listener.inhibited(1);
        }
        assert!(login.delay_eventually_closed(0));
        login.sleep(false);
        assert!(listener.resumed(Duration::from_secs(1)));

        session_release.close();
        listener.connected(FIRST, false, Duration::from_secs(1));
    }
}
