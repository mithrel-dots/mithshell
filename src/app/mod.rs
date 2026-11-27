mod client;
mod events;
mod memory;
mod routing;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    os::unix::net::UnixListener,
    path::PathBuf,
    rc::Rc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use async_channel::{Receiver, Sender};
use gtk::{Application, CssProvider, gdk, gio, glib, prelude::*};
use log::{debug, error, info, warn};

use crate::{
    cli::{Cli, Command, SetupCommand},
    config::{self, AppConfig, PaletteEngine, ThemeConfig},
    hyprland,
    ipc::{self, IncomingRequest, IpcCommand, MonitorTarget, OsdKind, RequestLifetime, Response},
    latency,
    lock::{
        self, AuthEvent, AuthRequest,
        logind::{LogindCommand, LogindEvent},
    },
    media,
    notifications::{self, CloseReason, NotificationCommand, NotificationEvent},
    preview::{self, PreviewEvent, PreviewRequest},
    setup,
    state::{
        HyprlandSnapshot, MediaState, Notification, OsdState, Palette, TrayItem, Urgency,
        WeatherState,
    },
    system,
    tarragon::{self, TarragonCommand, TarragonEvent, TarragonSnapshot, TarragonStatus},
    theme, tray,
    ui::{
        self, IslandActions, IslandWindow, LockActions, LockAnimation, LockPowerAction,
        LockSession, LockStateAction, LockSubmitAction,
    },
    weather,
};

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Completions { shell } => {
            client::generate_completions(shell);
            Ok(())
        }
        Command::Setup {
            command: SetupCommand::Tarragon(args),
        } => setup::install_tarragon(args),
        Command::Daemon {
            config,
            no_animations,
            test_battery,
            no_global_services,
        } => run_daemon(
            ipc::socket_path(cli.socket)?,
            config,
            !no_animations,
            test_battery,
            no_global_services,
        ),
        command => client::run(ipc::socket_path(cli.socket)?, command),
    }
}

fn format_inhibit_duration(duration_ms: u64) -> String {
    for (suffix, unit_ms) in [
        ("d", 86_400_000),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1_000),
    ] {
        if duration_ms.is_multiple_of(unit_ms) {
            return format!("{}{suffix}", duration_ms / unit_ms);
        }
    }
    format!("{duration_ms}ms")
}

fn run_daemon(
    socket_path: PathBuf,
    config_override: Option<PathBuf>,
    animations: bool,
    test_battery: Option<u8>,
    no_global_services: bool,
) -> Result<()> {
    memory::configure_allocator();
    let config_path = config::config_path(config_override)?;
    let config = AppConfig::load(&config_path)?;
    let listener = RefCell::new(Some(ipc::bind_runtime_socket(&socket_path)?));
    if latency::init() {
        info!("latency tracing enabled; read it with `mithshell latency`");
    }

    let application = Application::builder()
        .application_id("dev.mithrel.mithshell")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let controller_holder = Rc::new(RefCell::new(None::<Rc<Controller>>));
    let activate_holder = controller_holder.clone();
    let startup_error = Rc::new(Cell::new(None));
    let activate_error = startup_error.clone();
    application.connect_activate(move |application| {
        let Some(listener) = listener.borrow_mut().take() else {
            return;
        };
        match Controller::new(
            application,
            config_path.clone(),
            config.clone(),
            listener,
            animations,
            test_battery,
            no_global_services,
            StartupHooks::production(),
        ) {
            Ok(controller) => {
                controller.clone().start();
                if !no_global_services {
                    crate::voice::start(application, &config, animations);
                }
                *activate_holder.borrow_mut() = Some(controller);
            }
            Err(error) => {
                activate_error.set(Some(error));
                application.quit();
            }
        }
    });

    // Clap already consumed the process arguments; keep GTK from parsing daemon flags again.
    let status = application.run_with_args(&["mithshell"]);
    controller_holder.borrow_mut().take();
    if let Some(error) = startup_error.take() {
        return Err(error).context("failed to start mithshell");
    }
    if status == glib::ExitCode::SUCCESS {
        Ok(())
    } else {
        bail!("GTK application exited with {status:?}")
    }
}

struct Controller {
    application: Application,
    config_path: PathBuf,
    config: RefCell<AppConfig>,
    theme_config: RefCell<ThemeConfig>,
    palette: RefCell<Palette>,
    css_provider: CssProvider,
    user_css_provider: CssProvider,
    hyprland: RefCell<HyprlandSnapshot>,
    system: RefCell<system::SystemState>,
    media: RefCell<Option<MediaState>>,
    weather: RefCell<Option<WeatherState>>,
    tray: RefCell<Vec<TrayItem>>,
    phones: RefCell<Vec<crate::state::PhoneState>>,
    visualizer: RefCell<media::VisualizerLevels>,
    tarragon_connected: Cell<bool>,
    tarragon_search: RefCell<Option<tarragon::SearchInput>>,
    tarragon_connection_error: RefCell<Option<String>>,
    tarragon_snapshot: RefCell<Option<TarragonSnapshot>>,
    tarragon_status: RefCell<Option<TarragonStatus>>,
    pending_volume: Cell<Option<u8>>,
    audio_mutation_sender: Sender<system::AudioMutation>,
    islands: RefCell<HashMap<String, Rc<IslandWindow>>>,
    /// `Some` exactly while the session is locked.
    lock: RefCell<Option<Rc<LockSession>>>,
    animations: bool,
    /// Test-only isolation mode. This is intentionally process-local and is
    /// never inferred from configuration, so ordinary daemon behavior stays
    /// unchanged.
    no_global_services: bool,
    theme_sender: Sender<ThemeResult>,
    theme_generation: theme::Generation,
    theme_pending: Cell<bool>,
    theme_commit_pending: Cell<bool>,
    gtk_refresh_deferred: Cell<bool>,
    theme_last_error: RefCell<Option<String>>,
    weather_generation: theme::Generation,
    auth_sender: Sender<AuthRequest>,
    logind_sender: Sender<LogindCommand>,
    logind_session_path: RefCell<Option<String>>,
    logind_last_error: RefCell<Option<String>>,
    tarragon_sender: Sender<TarragonCommand>,
    preview_sender: Sender<PreviewRequest>,
    /// Bounded, most-recent-first notification history backing every
    /// island's dashboard notification card. Capacity comes from
    /// `notifications.max_history`, re-read each time a notification lands.
    notifications: RefCell<Vec<Notification>>,
    notification_epochs: RefCell<NotificationEpochRegistry>,
    notification_inhibition: Cell<NotificationInhibition>,
    notification_inhibition_generation: Cell<u64>,
    notification_command_sender: Sender<NotificationCommand>,
    _media_listener: thread::JoinHandle<()>,
    _visualizer_listener: thread::JoinHandle<()>,
    _telemetry_listener: thread::JoinHandle<()>,
    weather_listener: Option<weather::Poller>,
    tray_runtime: RefCell<TrayRuntime>,
    _phone_listener: Option<thread::JoinHandle<()>>,
    _notification_listener: Option<thread::JoinHandle<()>>,
    tarragon_listener: Option<thread::JoinHandle<()>>,
    preview_listener: Option<thread::JoinHandle<()>>,
    logind_listener: Option<thread::JoinHandle<()>>,
    _gtk_css_watcher: Option<thread::JoinHandle<()>>,
}

struct ThemeResult {
    generation: u64,
    palette: Result<Palette>,
    config: ThemeConfig,
    commit: Option<ThemeCommit>,
}

struct ThemeCommit {
    action: ThemeCommitAction,
    reply: Sender<Result<()>>,
    lifetime: Option<RequestLifetime>,
}

enum ThemeCommitAction {
    Save,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartupServices {
    notifications: bool,
    logind: bool,
    tarragon: bool,
    tray: bool,
}

type TrayFactory = fn(Sender<Vec<TrayItem>>) -> tray::Listener;

struct TrayRuntime {
    listener: Option<tray::Listener>,
    generation: u64,
    allowed: bool,
    factory: TrayFactory,
}

impl TrayRuntime {
    fn configure(
        &mut self,
        enabled: bool,
        cached: &mut Vec<TrayItem>,
    ) -> Option<(u64, Receiver<Vec<TrayItem>>)> {
        let enabled = enabled && self.allowed;
        if !enabled {
            cached.clear();
        }
        if enabled == self.listener.is_some() {
            return None;
        }
        self.generation += 1;
        cached.clear();
        // Cancel without blocking GTK. The listener serializes replacement
        // setup behind the old connection's resource cleanup.
        self.listener.take();
        if !enabled {
            return None;
        }
        let (sender, receiver) = async_channel::unbounded();
        self.listener = Some((self.factory)(sender));
        Some((self.generation, receiver))
    }

    fn accepts(&self, generation: u64) -> bool {
        self.listener.is_some() && self.generation == generation
    }
}
type TarragonFactory =
    fn(Sender<TarragonEvent>) -> (Sender<TarragonCommand>, thread::JoinHandle<()>);
type NotificationFactory =
    fn(Sender<NotificationEvent>) -> (Sender<NotificationCommand>, thread::JoinHandle<()>);
type LogindFactory = fn(Sender<LogindEvent>) -> (Sender<LogindCommand>, thread::JoinHandle<()>);

#[derive(Clone, Copy)]
struct StartupHooks {
    /// Test fixtures replace all passive workers so constructing a Controller
    /// cannot touch a desktop, system bus, or network.
    skip_passive_workers: bool,
    tray: TrayFactory,
    tarragon: TarragonFactory,
    notifications: NotificationFactory,
    logind: LogindFactory,
}

impl StartupHooks {
    fn production() -> Self {
        Self {
            skip_passive_workers: false,
            tray: tray::start_listener,
            tarragon: tarragon::start_listener,
            notifications: notifications::start_server,
            logind: lock::logind::start_listener,
        }
    }
}

fn idle_worker() -> thread::JoinHandle<()> {
    thread::spawn(|| {})
}

fn closed_sender<T>() -> Sender<T> {
    let (sender, receiver) = async_channel::unbounded();
    drop(receiver);
    sender
}

impl StartupServices {
    fn for_daemon(no_global_services: bool) -> Self {
        if no_global_services {
            // Do not resolve or connect to any shared service. In particular,
            // TarraGon's normal resolver may select TARRAGON_UI_SOCKET,
            // XDG_RUNTIME_DIR, or its /tmp fallback.
            Self {
                notifications: false,
                logind: false,
                tarragon: false,
                tray: false,
            }
        } else {
            Self {
                notifications: true,
                logind: true,
                tarragon: true,
                tray: true,
            }
        }
    }
}

#[derive(Default)]
struct NotificationEpochRegistry {
    next: u64,
    /// Popup generations, removed when presentation times out.
    active: HashMap<u32, u64>,
    /// Protocol-live records, including retained history after popup timeout.
    live: HashMap<u32, Notification>,
    /// Transients have no history lifetime bound; track a separate newest-
    /// first budget, also covering inhibited/no-output/persistent deliveries.
    transient_order: Vec<crate::state::NotificationIdentity>,
    /// Timeouts for deliveries without a presentation. Removed on expiry,
    /// replacement, discard, or reload instead of accumulating dead sources.
    unpresented_timeouts: HashMap<u32, glib::SourceId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotificationInhibition {
    Off,
    Indefinite,
    Until(SystemTime),
}

impl NotificationInhibition {
    fn active(self) -> bool {
        !matches!(self, Self::Off)
    }

    fn toggled(self) -> Self {
        if self.active() {
            Self::Off
        } else {
            Self::Indefinite
        }
    }

    fn at(self, now: SystemTime) -> Self {
        match self {
            Self::Until(deadline) if deadline <= now => Self::Off,
            _ => self,
        }
    }

    fn remaining(self, now: SystemTime) -> Option<Duration> {
        match self {
            Self::Until(deadline) => deadline.duration_since(now).ok(),
            Self::Off | Self::Indefinite => None,
        }
    }
}

impl NotificationEpochRegistry {
    fn register(&mut self, id: u32) -> (u64, bool) {
        if let Some(source) = self.unpresented_timeouts.remove(&id) {
            source.remove();
        }
        self.next = self.next.wrapping_add(1).max(1);
        let replacing = self.active.insert(id, self.next).is_some();
        (self.next, replacing)
    }

    fn expire(&mut self, id: u32, epoch: u64) -> bool {
        if self.active.get(&id).copied() != Some(epoch) {
            return false;
        }
        self.active.remove(&id);
        if let Some(source) = self.unpresented_timeouts.remove(&id) {
            source.remove();
        }
        true
    }

    fn remove(&mut self, id: u32) -> bool {
        if let Some(source) = self.unpresented_timeouts.remove(&id) {
            source.remove();
        }
        self.transient_order.retain(|target| target.id != id);
        let presented = self.active.remove(&id).is_some();
        self.live.remove(&id).is_some() || presented
    }

    fn clear_presentations(&mut self) {
        for source in self.unpresented_timeouts.drain().map(|(_, source)| source) {
            source.remove();
        }
        self.active.clear();
    }
}

impl Controller {
    #[allow(clippy::too_many_arguments)]
    fn new(
        application: &Application,
        config_path: PathBuf,
        config: AppConfig,
        listener: UnixListener,
        animations: bool,
        test_battery: Option<u8>,
        no_global_services: bool,
        hooks: StartupHooks,
    ) -> Result<Rc<Self>> {
        let startup_services = StartupServices::for_daemon(no_global_services);
        let mut initial_theme = config.theme.clone();
        if let Some(theme_override) = theme::load_override()? {
            theme::apply_override(&mut initial_theme, theme_override);
        }
        let fallback = theme::generate(&crate::config::ThemeConfig::default())?;
        // Probe before building widgets so every icon uses the same coverage.
        ui::icon::probe_coverage();
        let css_provider = ui::install_styles(&fallback);
        let user_css_provider =
            ui::install_user_styles(&crate::config::colors_css_path(&config_path));
        let (theme_sender, theme_receiver) = async_channel::unbounded();
        let (media_sender, media_receiver) = async_channel::unbounded();
        let media_listener = if hooks.skip_passive_workers {
            idle_worker()
        } else {
            media::start_listener(media_sender)
        };
        let (visualizer_sender, visualizer_receiver) = async_channel::bounded(2);
        let visualizer_listener = if hooks.skip_passive_workers {
            idle_worker()
        } else {
            media::start_visualizer(visualizer_sender)
        };
        let (audio_mutation_sender, audio_mutation_receiver) = async_channel::unbounded();
        let _audio_mutation_worker = if hooks.skip_passive_workers {
            drop(audio_mutation_receiver);
            idle_worker()
        } else {
            system::start_audio_mutation_worker(audio_mutation_receiver)
        };
        let (telemetry_sender, telemetry_receiver) = async_channel::bounded(1);
        let telemetry_listener = if hooks.skip_passive_workers {
            idle_worker()
        } else {
            crate::telemetry::start_sampler(telemetry_sender, telemetry_receiver.clone())
        };
        let (weather_sender, weather_receiver) = async_channel::unbounded();
        let weather_generation = theme::Generation::default();
        let generation = weather_generation.next();
        let weather_listener = (!hooks.skip_passive_workers).then(|| {
            weather::start_poller(
                generation,
                config.weather.provider,
                config.weather.city.clone(),
                weather_sender,
            )
        });
        let (phone_sender, phone_receiver) = async_channel::unbounded();
        let phone_listener = (!no_global_services && !hooks.skip_passive_workers)
            .then(|| crate::kdeconnect::start_listener(phone_sender));
        let mut tray_runtime = TrayRuntime {
            listener: None,
            generation: 0,
            allowed: startup_services.tray,
            factory: hooks.tray,
        };
        let mut tray_cache = Vec::new();
        let tray_subscription = tray_runtime.configure(config.tray.enabled, &mut tray_cache);
        let (tarragon_event_sender, tarragon_event_receiver) = async_channel::unbounded();
        let (tarragon_sender, tarragon_listener) = if startup_services.tarragon {
            let (sender, listener) = (hooks.tarragon)(tarragon_event_sender);
            (sender, Some(listener))
        } else {
            drop(tarragon_event_sender);
            (closed_sender(), None)
        };
        let (preview_event_sender, preview_event_receiver) = async_channel::unbounded();
        let (preview_sender, preview_listener) = if hooks.skip_passive_workers {
            (closed_sender(), idle_worker())
        } else {
            preview::start_loader(preview_event_sender)
        };
        let (gtk_css_sender, gtk_css_receiver) = async_channel::unbounded();
        let gtk_css_watcher = if hooks.skip_passive_workers {
            None
        } else {
            theme::watch_gtk_css(gtk_css_sender)
        };
        let (notification_event_sender, notification_event_receiver) = async_channel::unbounded();
        let (notification_command_sender, notification_listener) = if startup_services.notifications
        {
            let (sender, listener) = (hooks.notifications)(notification_event_sender);
            (sender, Some(listener))
        } else {
            drop(notification_event_sender);
            (closed_sender(), None)
        };
        // Resolved once here rather than at lock time so a broken PAM
        // configuration shows up in the log at startup, while the user can
        // still do something about it.
        let pam_service = lock::service_name(config.lock.pam_service.as_deref());
        let (auth_event_sender, auth_event_receiver) = async_channel::unbounded();
        let auth_sender = if hooks.skip_passive_workers {
            closed_sender()
        } else {
            lock::start_authenticator(pam_service, auth_event_sender)
        };
        let (logind_event_sender, logind_event_receiver) = async_channel::unbounded();
        let (logind_sender, logind_listener) = if startup_services.logind {
            let (sender, listener) = (hooks.logind)(logind_event_sender);
            (sender, Some(listener))
        } else {
            drop(logind_event_sender);
            (closed_sender(), None)
        };

        let controller = Rc::new(Self {
            application: application.clone(),
            config_path,
            config: RefCell::new(config),
            theme_config: RefCell::new(initial_theme),
            palette: RefCell::new(fallback),
            css_provider,
            user_css_provider,
            hyprland: RefCell::new(HyprlandSnapshot::default()),
            system: RefCell::new(system::SystemState::new(test_battery)),
            media: RefCell::new(None),
            weather: RefCell::new(None),
            tray: RefCell::new(tray_cache),
            phones: RefCell::new(Vec::new()),
            visualizer: RefCell::new([0; media::VISUALIZER_BARS]),
            tarragon_connected: Cell::new(false),
            tarragon_snapshot: RefCell::new(None),
            tarragon_search: RefCell::new(None),
            tarragon_connection_error: RefCell::new(None),
            tarragon_status: RefCell::new(None),
            pending_volume: Cell::new(None),
            audio_mutation_sender,
            islands: RefCell::new(HashMap::new()),
            lock: RefCell::new(None),
            animations,
            no_global_services,
            theme_sender,
            theme_generation: theme::Generation::default(),
            theme_pending: Cell::new(false),
            theme_commit_pending: Cell::new(false),
            gtk_refresh_deferred: Cell::new(false),
            theme_last_error: RefCell::new(None),
            weather_generation,
            auth_sender,
            logind_sender,
            logind_session_path: RefCell::new(None),
            logind_last_error: RefCell::new(None),
            tarragon_sender,
            preview_sender,
            notifications: RefCell::new(Vec::new()),
            notification_epochs: RefCell::new(NotificationEpochRegistry::default()),
            notification_inhibition: Cell::new(NotificationInhibition::Off),
            notification_inhibition_generation: Cell::new(0),
            notification_command_sender,
            _media_listener: media_listener,
            _visualizer_listener: visualizer_listener,
            _telemetry_listener: telemetry_listener,
            weather_listener,
            tray_runtime: RefCell::new(tray_runtime),
            _phone_listener: phone_listener,
            _notification_listener: notification_listener,
            tarragon_listener,
            preview_listener: Some(preview_listener),
            logind_listener,
            _gtk_css_watcher: gtk_css_watcher,
        });

        let (ipc_sender, ipc_receiver) = async_channel::bounded(ipc::MAX_CLIENTS);
        ipc::start_server(listener, ipc_sender)?;
        controller.attach_ipc(ipc_receiver);

        let (hypr_sender, hypr_receiver) = async_channel::unbounded();
        if !hooks.skip_passive_workers {
            hyprland::start_listener(hypr_sender);
            controller.attach_hyprland(hypr_receiver);
        }

        let (system_sender, system_receiver) = async_channel::unbounded();
        if !hooks.skip_passive_workers {
            system::start_poller(system_sender);
            controller.attach_system(system_receiver);
        }
        let (audio_sender, audio_receiver) = async_channel::unbounded();
        if !hooks.skip_passive_workers {
            system::start_audio_listener(audio_sender);
            controller.attach_audio(audio_receiver);
        }
        controller.attach_media(media_receiver);
        controller.attach_weather(weather_receiver);
        if let Some((generation, receiver)) = tray_subscription {
            controller.attach_tray(receiver, generation);
        }
        controller.attach_phones(phone_receiver);
        controller.attach_visualizer(visualizer_receiver);
        controller.attach_telemetry(telemetry_receiver);
        if startup_services.tarragon {
            controller.attach_tarragon(tarragon_event_receiver);
        }
        controller.attach_preview(preview_event_receiver);
        controller.attach_theme(theme_receiver);
        controller.attach_auth(auth_event_receiver);
        if startup_services.logind {
            controller.attach_logind(logind_event_receiver);
        }
        controller.attach_notifications(notification_event_receiver);
        controller.attach_gtk_theme_watch();
        controller.attach_gtk_css_watch(gtk_css_receiver);

        Ok(controller)
    }

    fn start(self: Rc<Self>) {
        self.reconcile_monitors();
        self.generate_theme(self.theme_config.borrow().clone());

        if let Some(display) = gdk::Display::default() {
            let monitors = display.monitors();
            let weak = Rc::downgrade(&self);
            monitors.connect_items_changed(move |_, _, _, _| {
                if let Some(controller) = weak.upgrade() {
                    controller.reconcile_monitors();
                    // Deliberately not touched here: a `LockSession` tracks
                    // hotplugged outputs itself, through the session lock
                    // instance's own `monitor` signal.
                }
            });
        }
        info!(
            "mithshell started with config {}",
            self.config_path.display()
        );
    }

    fn attach_ipc(self: &Rc<Self>, receiver: Receiver<IncomingRequest>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(incoming) = receiver.recv().await {
                // Waiting for a palette must not block other requests.
                let weak = weak.clone();
                glib::MainContext::default().spawn_local(async move {
                    incoming
                        .dispatch(async |command, lifetime| match weak.upgrade() {
                            Some(controller) => {
                                controller.handle_command(command, Some(lifetime)).await
                            }
                            None => Response::error("daemon is shutting down"),
                        })
                        .await;
                });
            }
        });
    }

    fn attach_tarragon(self: &Rc<Self>, receiver: Receiver<TarragonEvent>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = receiver.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                match event {
                    TarragonEvent::Connection { connected, message } => {
                        controller.tarragon_connected.set(connected);
                        controller
                            .tarragon_connection_error
                            .replace(message.clone());
                        if !connected {
                            *controller.tarragon_snapshot.borrow_mut() = None;
                        }
                        for island in controller.islands.borrow().values() {
                            island.update_tarragon_connection(connected, message.as_deref());
                        }
                        if let Some(message) = message {
                            warn!("{message}");
                        }
                    }
                    TarragonEvent::Results(snapshot) => {
                        if !controller.is_current_search(snapshot.submission) {
                            continue;
                        }
                        latency::mark_results();
                        for island in controller.islands.borrow().values() {
                            island.update_tarragon_results(&snapshot);
                        }
                        *controller.tarragon_snapshot.borrow_mut() = Some(snapshot);
                    }
                    TarragonEvent::Status(status) => {
                        for island in controller.islands.borrow().values() {
                            island.update_tarragon_status(&status);
                        }
                        *controller.tarragon_status.borrow_mut() = Some(status);
                    }
                    TarragonEvent::Reload { success, message } => {
                        for island in controller.islands.borrow().values() {
                            island.update_tarragon_reload(success, &message);
                        }
                        if success {
                            let _ = controller.tarragon_sender.try_send(TarragonCommand::Status);
                            info!("TarraGon: {message}");
                        } else {
                            warn!("TarraGon reload failed: {message}");
                        }
                    }
                    TarragonEvent::Error(message) => {
                        for island in controller.islands.borrow().values() {
                            island.update_tarragon_reload(false, &message);
                        }
                        warn!("TarraGon protocol error: {message}");
                    }
                    TarragonEvent::QueryError {
                        submission,
                        message,
                    } => {
                        if controller.is_current_search(submission) {
                            controller.tarragon_snapshot.borrow_mut().take();
                            for island in controller.islands.borrow().values() {
                                island.update_query_error(submission, &message);
                            }
                        }
                    }
                    TarragonEvent::Selection {
                        owner,
                        success,
                        message,
                    } => {
                        if let Some(island) = controller
                            .islands
                            .borrow()
                            .values()
                            .find(|island| island.owns_tarragon_selection(owner))
                        {
                            island.update_tarragon_selection(owner, success, &message);
                        }
                        if success {
                            info!("TarraGon: {message}");
                        } else {
                            warn!("TarraGon action failed: {message}");
                        }
                    }
                }
            }
        });
    }

    fn is_current_search(&self, submission: u64) -> bool {
        self.tarragon_search
            .borrow()
            .as_ref()
            .is_some_and(|input| input.id == submission)
    }

    /// Routes PAM worker messages back to the lock screen.
    ///
    /// A granted attempt may start the lock session's exit transition.
    fn attach_auth(self: &Rc<Self>, receiver: Receiver<AuthEvent>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = receiver.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                // Clone the handle out before calling into it: `resolve` can
                // grant an unlock synchronously, and the resulting `on_ended`
                // callback takes this same RefCell mutably -- holding a
                // borrow across the call would panic.
                let Some(session) = controller.lock.borrow().clone() else {
                    continue;
                };
                match event {
                    AuthEvent::Progress {
                        generation,
                        message,
                    } => {
                        session.progress(generation, &message);
                    }
                    AuthEvent::Prompt { generation, prompt } => {
                        session.prompt(generation, prompt);
                    }
                    AuthEvent::Result {
                        generation,
                        outcome,
                    } => {
                        session.resolve(generation, &outcome);
                    }
                }
            }
        });
    }

    /// Bridges systemd-logind's session signals onto the lock screen.
    ///
    /// `Lock`/`Unlock` are what `loginctl lock-session`, idle daemons, and
    /// systemd's own `IdleAction=lock` emit. Honouring them is what makes
    /// this shell participate in the session properly rather than only
    /// locking when `mithshell lock` is run by hand.
    fn attach_logind(self: &Rc<Self>, receiver: Receiver<LogindEvent>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = receiver.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                match event {
                    LogindEvent::LockRequested => {
                        if let Err(error) = controller.lock() {
                            error!("logind asked for a lock but it failed: {error:#}");
                        }
                    }
                    LogindEvent::UnlockRequested => {
                        // logind only forwards `Unlock` after its own polkit
                        // check, so this is the same trusted, PAM-bypassing
                        // path as `IpcCommand::Unlock` -- and equally
                        // deliberate.
                        if !controller.unlock() {
                            debug!("logind asked to unlock an unlocked session");
                        }
                    }
                    LogindEvent::Connected { session_path } => {
                        info!("logind session bridge active on {session_path}");
                        *controller.logind_session_path.borrow_mut() = Some(session_path);
                        controller.logind_last_error.borrow_mut().take();
                        // A reconnect may have missed transitions, and logind
                        // keeps whatever hint it was last told; restate it.
                        let locked = controller
                            .lock
                            .borrow()
                            .as_ref()
                            .is_some_and(|session| session.is_acquired());
                        let _ = controller
                            .logind_sender
                            .try_send(LogindCommand::SetLockedHint(locked));
                    }
                    LogindEvent::Unavailable { message } => {
                        controller.logind_session_path.borrow_mut().take();
                        *controller.logind_last_error.borrow_mut() = Some(message);
                    }
                }
            }
        });
    }

    fn attach_preview(self: &Rc<Self>, receiver: Receiver<PreviewEvent>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = receiver.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                if let Err(error) = &event.result {
                    warn!("preview for {} failed: {error}", event.monitor);
                }
                if let Some(island) = controller.islands.borrow().get(&event.monitor) {
                    island.apply_file_preview(event.generation, event.result);
                }
            }
        });
    }

    /// Routes `org.freedesktop.Notifications` traffic to the configured
    /// monitor targets and keeps every dashboard's bounded history in sync.
    fn attach_notifications(self: &Rc<Self>, receiver: Receiver<NotificationEvent>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = receiver.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                match event {
                    NotificationEvent::Show(notification) => {
                        if !controller.config.borrow().notifications.enabled {
                            let _ = controller.notification_command_sender.try_send(
                                NotificationCommand::Close {
                                    target: notification.identity(),
                                    reason: CloseReason::Expired,
                                },
                            );
                            continue;
                        }
                        let (epoch, replacing) = controller.register_notification(notification.id);
                        controller
                            .notification_epochs
                            .borrow_mut()
                            .live
                            .insert(notification.id, notification.clone());
                        {
                            let mut registry = controller.notification_epochs.borrow_mut();
                            registry
                                .transient_order
                                .retain(|target| target.id != notification.id);
                            if notification.transient {
                                registry.transient_order.insert(0, notification.identity());
                            }
                        }
                        controller.trim_transient_notifications();
                        controller.record_notification(notification.clone());
                        if controller
                            .notification_inhibition_at(SystemTime::now())
                            .active()
                        {
                            if replacing {
                                for island in controller.islands.borrow().values() {
                                    island.close_notification(notification.id);
                                }
                            }
                            controller.schedule_inhibited_notification_expiry(&notification, epoch);
                            continue;
                        }
                        match controller.popup_target_islands(
                            &MonitorTarget::Focused,
                            Some(notification.urgency),
                        ) {
                            Ok(islands) => {
                                if replacing {
                                    let target_names: HashSet<_> = islands
                                        .iter()
                                        .map(|island| island.monitor_name())
                                        .collect();
                                    for island in controller.islands.borrow().values() {
                                        if !target_names.contains(island.monitor_name()) {
                                            island.close_notification(notification.id);
                                        }
                                    }
                                }
                                for island in islands {
                                    island.show_notification(notification.clone(), epoch);
                                }
                            }
                            Err(error) => {
                                for island in controller.islands.borrow().values() {
                                    island.close_notification(notification.id);
                                }
                                warn!("cannot show notification: {error:#}");
                                controller
                                    .schedule_inhibited_notification_expiry(&notification, epoch);
                            }
                        }
                    }
                    NotificationEvent::Closed { target, .. } => {
                        controller.forget_notification(target);
                    }
                }
            }
        });
    }

    fn register_notification(&self, id: u32) -> (u64, bool) {
        self.notification_epochs.borrow_mut().register(id)
    }

    /// Inhibited notifications have no island presentation to own their
    /// timeout, so keep their D-Bus lifecycle moving from the controller.
    fn schedule_inhibited_notification_expiry(
        self: &Rc<Self>,
        notification: &Notification,
        epoch: u64,
    ) {
        let timeout_ms = notification
            .timeout
            .resolve(self.config.borrow().notifications.timeout_ms);
        let Some(timeout_ms) = timeout_ms else {
            return;
        };
        let id = notification.id;
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(Duration::from_millis(timeout_ms), move || {
            if let Some(controller) = weak.upgrade() {
                {
                    let mut registry = controller.notification_epochs.borrow_mut();
                    if registry.active.get(&id).copied() != Some(epoch) {
                        return;
                    }
                    registry.unpresented_timeouts.remove(&id);
                }
                controller.notification_expired(id, epoch);
            }
        });
        self.notification_epochs
            .borrow_mut()
            .unpresented_timeouts
            .insert(id, source);
    }

    fn notification_expired(self: &Rc<Self>, id: u32, epoch: u64) {
        if !self.notification_epochs.borrow_mut().expire(id, epoch) {
            return;
        }
        // A popup timeout is not a protocol close: retained notifications
        // must remain live so clients still accept their history actions.
        let transient = self
            .notification_epochs
            .borrow()
            .live
            .get(&id)
            .filter(|notification| notification.transient)
            .map(Notification::identity);
        if let Some(target) = transient {
            self.close_notification_record(target, CloseReason::Expired);
        }
        for island in self.islands.borrow().values() {
            island.close_notification(id);
        }
    }

    /// Inserts (or, for a `replaces_id` call, updates) a notification at
    /// the front of the history and trims it back to
    /// `notifications.max_history`.
    fn record_notification(self: &Rc<Self>, notification: Notification) {
        {
            let mut history = self.notifications.borrow_mut();
            history.retain(|existing| existing.id != notification.id);
            if !notification.transient {
                history.insert(0, notification);
            }
        }
        self.trim_notification_history();
        self.refresh_notification_dashboard();
    }

    fn trim_notification_history(self: &Rc<Self>) {
        let capacity = self.config.borrow().notifications.max_history.max(1);
        self.dismiss_notification_history_after(capacity);
    }

    fn dismiss_notification_history_after(self: &Rc<Self>, keep: usize) -> bool {
        let removed = {
            let mut history = self.notifications.borrow_mut();
            if history.len() <= keep {
                return false;
            }
            history.split_off(keep)
        };
        for notification in removed {
            self.close_notification_delivery(notification.identity(), CloseReason::Dismissed);
        }
        true
    }

    fn trim_transient_notifications(self: &Rc<Self>) {
        // Reuse the existing history-sized budget as an independent lifetime
        // limit, including unpresented deliveries; never mix transients into
        // the archive or evict legitimate retained history/residents.
        let capacity = self.config.borrow().notifications.max_history.max(1);
        let discarded: Vec<_> = self
            .notification_epochs
            .borrow()
            .transient_order
            .iter()
            .skip(capacity)
            .copied()
            .collect();
        for target in discarded {
            self.close_notification_record(target, CloseReason::Expired);
        }
    }

    fn remove_notification_record(self: &Rc<Self>, target: crate::state::NotificationIdentity) {
        {
            let mut history = self.notifications.borrow_mut();
            let Some(index) = history.iter().position(|item| item.identity() == target) else {
                return;
            };
            history.remove(index);
        }
        self.refresh_notification_dashboard();
    }

    fn refresh_notification_dashboard(self: &Rc<Self>) {
        let history = self.notifications.borrow();
        for island in self.islands.borrow().values() {
            island.update_notification_history(history.as_slice());
        }
    }

    fn clear_notification_history(self: &Rc<Self>) {
        if self.dismiss_notification_history_after(0) {
            self.refresh_notification_dashboard();
        }
    }

    fn set_notification_inhibition(
        self: &Rc<Self>,
        inhibition: NotificationInhibition,
    ) -> NotificationInhibition {
        let now = SystemTime::now();
        let inhibition = inhibition.at(now);
        let generation = self
            .notification_inhibition_generation
            .get()
            .wrapping_add(1);
        self.notification_inhibition_generation.set(generation);
        self.apply_notification_inhibition(inhibition, now);

        if matches!(inhibition, NotificationInhibition::Until(_)) {
            // GLib timers use 32-bit millisecond intervals; sample the wall deadline on each tick.
            let weak = Rc::downgrade(self);
            glib::timeout_add_local(Duration::from_secs(1), move || {
                let Some(controller) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                controller.tick_notification_inhibition(generation, SystemTime::now())
            });
        }
        inhibition
    }

    fn tick_notification_inhibition(&self, generation: u64, now: SystemTime) -> glib::ControlFlow {
        let inhibition = self.notification_inhibition.get();
        if self.notification_inhibition_generation.get() != generation
            || !matches!(inhibition, NotificationInhibition::Until(_))
        {
            return glib::ControlFlow::Break;
        }
        let inhibition = inhibition.at(now);
        self.apply_notification_inhibition(inhibition, now);
        if inhibition.active() {
            glib::ControlFlow::Continue
        } else {
            glib::ControlFlow::Break
        }
    }

    fn notification_inhibition_at(&self, now: SystemTime) -> NotificationInhibition {
        let previous = self.notification_inhibition.get();
        let inhibition = previous.at(now);
        if inhibition != previous {
            self.apply_notification_inhibition(inhibition, now);
        }
        inhibition
    }

    fn apply_notification_inhibition(&self, inhibition: NotificationInhibition, now: SystemTime) {
        self.notification_inhibition.set(inhibition);
        for island in self.islands.borrow().values() {
            island.update_notification_inhibition(inhibition.active(), inhibition.remaining(now));
        }
    }

    fn notification_inhibition_status(&self) -> serde_json::Value {
        let now = SystemTime::now();
        let inhibition = self.notification_inhibition_at(now);
        let (mode, until, remaining) = match inhibition {
            NotificationInhibition::Off => ("off", None, None),
            NotificationInhibition::Indefinite => ("indefinite", None, None),
            NotificationInhibition::Until(deadline) => {
                let until = deadline
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64);
                let remaining = inhibition
                    .remaining(now)
                    .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64);
                ("timed", until, remaining)
            }
        };
        serde_json::json!({
            "active": inhibition.active(),
            "mode": mode,
            "until_unix_ms": until,
            "remaining_ms": remaining,
        })
    }

    fn forget_notification(self: &Rc<Self>, target: crate::state::NotificationIdentity) -> bool {
        let forgotten = self.forget_notification_delivery(target);
        if forgotten {
            self.remove_notification_record(target);
        }
        forgotten
    }

    /// Reconcile an exact delivery only. A late worker closure must never
    /// remove a newer Show with the same protocol ID.
    fn forget_notification_delivery(
        self: &Rc<Self>,
        target: crate::state::NotificationIdentity,
    ) -> bool {
        if !self
            .notification_epochs
            .borrow()
            .live
            .get(&target.id)
            .is_some_and(|notification| notification.identity() == target)
        {
            return false;
        }
        self.notification_epochs.borrow_mut().remove(target.id);
        for island in self.islands.borrow().values() {
            island.close_notification(target.id);
        }
        true
    }

    fn close_notification_record(
        self: &Rc<Self>,
        target: crate::state::NotificationIdentity,
        reason: CloseReason,
    ) {
        if self.close_notification_delivery(target, reason) {
            self.remove_notification_record(target);
        }
    }

    fn close_notification_delivery(
        self: &Rc<Self>,
        target: crate::state::NotificationIdentity,
        reason: CloseReason,
    ) -> bool {
        if !self.forget_notification_delivery(target) {
            return false;
        }
        let _ = self
            .notification_command_sender
            .try_send(NotificationCommand::Close { target, reason });
        true
    }

    fn dismiss_notification(self: &Rc<Self>, target: crate::state::NotificationIdentity) {
        self.close_notification_record(target, CloseReason::Dismissed);
    }

    /// Only offered actions on live notifications may be invoked. Resident
    /// notifications remain available; other notifications close after the
    /// action signal, never before it (clients retire their action handlers
    /// on NotificationClosed).
    fn invoke_notification_action(
        self: &Rc<Self>,
        target: crate::state::NotificationIdentity,
        action_key: String,
    ) {
        {
            let registry = self.notification_epochs.borrow();
            let Some(notification) = registry
                .live
                .get(&target.id)
                .filter(|notification| notification.identity() == target)
            else {
                return;
            };
            if !notification
                .actions
                .iter()
                .any(|action| action.key == action_key)
            {
                return;
            }
        }
        let _ = self
            .notification_command_sender
            .try_send(NotificationCommand::InvokeAction { target, action_key });
        // The worker owns non-resident closure atomically with invocation;
        // its revision-tagged Closed event reconciles the UI afterwards.
    }

    fn attach_theme(self: &Rc<Self>, receiver: Receiver<ThemeResult>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(ThemeResult {
                generation,
                palette,
                config,
                commit,
            }) = receiver.recv().await
            {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                if !controller.theme_generation.accepts(generation) {
                    if let Some(commit) = commit {
                        let _ = commit
                            .reply
                            .try_send(Err(anyhow::anyhow!("theme change superseded")));
                    }
                    continue;
                }
                controller.theme_pending.set(false);
                let result = palette.and_then(|palette| {
                    if let Some(commit) = &commit {
                        let override_theme = match commit.action {
                            ThemeCommitAction::Save => Some(theme::ThemeOverride {
                                source: config.source.clone(),
                                mode: config.mode,
                            }),
                            ThemeCommitAction::Reset => None,
                        };
                        theme::commit_override(override_theme.as_ref(), || {
                            if commit
                                .lifetime
                                .as_ref()
                                .is_some_and(|request| !request.is_valid())
                            {
                                bail!("theme request expired or disconnected before commit");
                            }
                            Ok(())
                        })?;
                        *controller.theme_config.borrow_mut() = config;
                    }
                    // Publication is serialized with acceptance on the GTK
                    // thread; background workers must never export directly.
                    if let Err(error) = theme::export_palette(&palette) {
                        warn!("failed to export current palette: {error:#}");
                        *controller.theme_last_error.borrow_mut() =
                            Some(format!("palette export failed: {error:#}"));
                    }
                    ui::update_styles(&controller.css_provider, &palette);
                    for island in controller.islands.borrow().values() {
                        island.update_palette();
                    }
                    *controller.palette.borrow_mut() = palette;
                    Ok(())
                });
                if let Err(error) = &result {
                    warn!("theme update failed: {error:#}");
                    *controller.theme_last_error.borrow_mut() = Some(format!("{error:#}"));
                }
                if let Some(commit) = commit {
                    let _ = commit.reply.try_send(result);
                }
                controller.theme_commit_pending.set(false);
                if controller.gtk_refresh_deferred.get() {
                    controller.regenerate_gtk_palette();
                }
            }
        });
    }

    /// Regenerates the palette whenever the system GTK theme changes, so
    /// `theme.engine = "gtk"` tracks live theme/light-dark switches instead
    /// of only updating on the next `mithshell reload` or restart.
    /// No-op when the active engine is Material, since that palette is
    /// independent of the system theme.
    fn attach_gtk_theme_watch(self: &Rc<Self>) {
        let Some(settings) = gtk::Settings::default() else {
            warn!("no GTK settings available; theme.engine = \"gtk\" will not live-update");
            return;
        };

        let weak = Rc::downgrade(self);
        settings.connect_gtk_application_prefer_dark_theme_notify(move |_| {
            if let Some(controller) = weak.upgrade() {
                controller.regenerate_gtk_palette();
            }
        });

        let weak = Rc::downgrade(self);
        settings.connect_notify_local(Some("gtk-theme-name"), move |_, _| {
            if let Some(controller) = weak.upgrade() {
                controller.regenerate_gtk_palette();
            }
        });
    }

    fn regenerate_gtk_palette(self: &Rc<Self>) {
        if self.theme_commit_pending.get() {
            self.gtk_refresh_deferred.set(true);
            return;
        }
        self.gtk_refresh_deferred.set(false);
        let config = self.theme_config.borrow().clone();
        if matches!(config.engine, PaletteEngine::Gtk) {
            self.generate_theme(config);
        }
    }

    /// Regenerates the palette whenever `$XDG_CONFIG_HOME/gtk-4.0/gtk.css`
    /// changes on disk, so `theme.engine = "gtk"` follows external palette
    /// generators (matugen, wallust, ...) rewriting it, without needing a
    /// restart -- GTK itself never re-reads that file for an already
    /// running process, so this is the only way to see those edits live.
    fn attach_gtk_css_watch(self: &Rc<Self>, receiver: Receiver<()>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while receiver.recv().await.is_ok() {
                // Tools often replace the file via write-then-rename,
                // firing more than one event per save; give the burst a
                // moment to land before coalescing it into one regenerate.
                glib::timeout_future(std::time::Duration::from_millis(150)).await;
                while receiver.try_recv().is_ok() {}
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                controller.regenerate_gtk_palette();
            }
        });
    }

    async fn handle_command(
        self: &Rc<Self>,
        command: IpcCommand,
        lifetime: Option<&RequestLifetime>,
    ) -> Response {
        match self.try_handle_command(command, lifetime).await {
            Ok(response) => response,
            Err(error) => Response::error(format!("{error:#}")),
        }
    }

    async fn try_handle_command(
        self: &Rc<Self>,
        command: IpcCommand,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<Response> {
        // Hidden launchers can still start applications, so reject them while locked.
        if self.lock.borrow().is_some()
            && matches!(
                command,
                IpcCommand::Toggle { .. }
                    | IpcCommand::Open { .. }
                    | IpcCommand::Search { .. }
                    | IpcCommand::Weather { .. }
            )
        {
            bail!("the session is locked");
        }
        match command {
            IpcCommand::Toggle { monitor } => {
                let targets = self.target_islands(&monitor)?;
                for island in targets {
                    island.toggle();
                }
                Ok(Response::ok("dashboard toggled"))
            }
            IpcCommand::Open { monitor } => {
                for island in self.target_islands(&monitor)? {
                    island.open();
                }
                Ok(Response::ok("dashboard opened"))
            }
            IpcCommand::Search { monitor } => {
                if !self.tarragon_connected.get() {
                    bail!("TarraGon is not connected");
                }
                for island in self.target_islands(&monitor)? {
                    island.open_search();
                }
                Ok(Response::ok("TarraGon search opened"))
            }
            IpcCommand::Weather { monitor } => {
                for island in self.target_islands(&monitor)? {
                    island.open_weather();
                }
                Ok(Response::ok("weather forecast opened"))
            }
            IpcCommand::Close { monitor } => {
                for island in self.target_islands(&monitor)? {
                    island.close();
                }
                Ok(Response::ok("island collapsed"))
            }
            IpcCommand::Osd {
                monitor,
                kind,
                value,
                timeout_ms,
            } => {
                let value = value.unwrap_or_else(|| self.current_osd_value(kind));
                let muted = kind == OsdKind::Volume
                    && self
                        .system
                        .borrow()
                        .snapshot()
                        .audio
                        .is_some_and(|audio| audio.muted);
                let islands = if monitor == MonitorTarget::Focused {
                    self.osd_target_islands(&monitor)?
                } else {
                    self.target_islands(&monitor)?
                };
                for island in islands {
                    island.show_osd(OsdState {
                        kind,
                        value,
                        muted,
                        timeout_ms,
                    });
                }
                Ok(Response::ok(format!("{kind:?} OSD shown")))
            }
            IpcCommand::Lock => {
                if self.lock()? {
                    Ok(Response::ok("session lock requested"))
                } else {
                    Ok(Response::ok("session is already locked"))
                }
            }
            IpcCommand::Unlock => {
                // Recovery bypasses PAM after IPC has verified the caller's uid.
                if self.unlock() {
                    Ok(Response::ok("unlock requested"))
                } else {
                    Ok(Response::ok("session is not locked"))
                }
            }
            IpcCommand::Reload => {
                self.reload_config()?;
                Ok(Response::ok("configuration reloaded"))
            }
            IpcCommand::Inhibit { duration_ms } => {
                let inhibition = if let Some(duration_ms) = duration_ms {
                    let deadline = SystemTime::now()
                        .checked_add(Duration::from_millis(duration_ms))
                        .context("notification inhibition duration is too large")?;
                    let inhibition =
                        self.set_notification_inhibition(NotificationInhibition::Until(deadline));
                    if inhibition.active() {
                        return Ok(Response::ok(format!(
                            "notifications inhibited for {}",
                            format_inhibit_duration(duration_ms)
                        )));
                    }
                    inhibition
                } else {
                    let inhibition = self.notification_inhibition_at(SystemTime::now()).toggled();
                    self.set_notification_inhibition(inhibition)
                };
                Ok(Response::ok(if inhibition.active() {
                    "notifications inhibited"
                } else {
                    "notifications enabled"
                }))
            }
            IpcCommand::Status => {
                let windows: serde_json::Map<String, serde_json::Value> = self
                    .islands
                    .borrow()
                    .iter()
                    .map(|(name, island)| (name.clone(), island.debug_state()))
                    .collect();
                let data = serde_json::json!({
                    "config": self.config_path,
                    "windows": windows,
                    "hyprland": &*self.hyprland.borrow(),
                    "system": self.system.borrow().snapshot(),
                    "media": &*self.media.borrow(),
                    "weather": &*self.weather.borrow(),
                    "phones": &*self.phones.borrow(),
                    "notifications": &*self.notifications.borrow(),
                    "notification_inhibition": self.notification_inhibition_status(),
                    "tarragon": {
                        "connected": self.tarragon_connected.get(),
                        "results": self.tarragon_snapshot.borrow().as_ref().map_or(0, |snapshot| snapshot.list.len()),
                        "plugins": self.tarragon_status.borrow().as_ref().map_or(0, |status| status.plugins.len()),
                    },
                    "palette": &*self.palette.borrow(),
                    "theme": {
                        "pending": self.theme_pending.get(),
                        "error": &*self.theme_last_error.borrow(),
                    },
                    "lock": self.lock.borrow().as_ref().map(|session| session.debug_state()),
                    "logind": {
                        "session": &*self.logind_session_path.borrow(),
                        "error": &*self.logind_last_error.borrow(),
                    },
                });
                Ok(Response::with_data("daemon is running", data))
            }
            IpcCommand::Latency { reset } => {
                if reset {
                    latency::reset();
                    return Ok(Response::ok("latency samples cleared"));
                }
                if latency::enabled() {
                    Ok(Response::with_data("latency report", latency::report()))
                } else {
                    Ok(Response::with_data(
                        "latency tracing is disabled; restart the daemon with MITHSHELL_TRACE_LATENCY=1",
                        latency::report(),
                    ))
                }
            }
            IpcCommand::ThemeSet {
                source,
                mode,
                persist,
            } => {
                let mut theme_config = self.theme_config.borrow().clone();
                theme_config.source = source;
                if let Some(mode) = mode {
                    theme_config.mode = mode;
                }
                self.set_theme(theme_config, persist, lifetime).await?;
                Ok(Response::ok(if persist {
                    "theme override saved"
                } else {
                    "theme generation started"
                }))
            }
            IpcCommand::ThemeMode { mode, persist } => {
                let mut theme_config = self.theme_config.borrow().clone();
                theme_config.mode = mode;
                self.set_theme(theme_config, persist, lifetime).await?;
                Ok(Response::ok("theme mode updated"))
            }
            IpcCommand::ThemeCurrent => Ok(Response::with_data(
                "active palette",
                serde_json::to_value(&*self.palette.borrow())?,
            )),
            IpcCommand::ThemeReset => {
                let base = AppConfig::load(&self.config_path)?.theme;
                self.commit_theme(base, ThemeCommitAction::Reset, lifetime)
                    .await?;
                Ok(Response::ok("theme override reset"))
            }
        }
    }

    /// Requests a session lock on every output, via `ext-session-lock-v1`.
    ///
    /// Collapses the dashboard/search views first purely for state hygiene
    /// (so they aren't left open once unlocked) -- it is not what hides
    /// them while locked. The compositor does that itself, for every
    /// normal client's surface, the moment the lock is acquired, and it
    /// does not undo that if this process dies. That guarantee comes
    /// entirely from the protocol; nothing in this function provides it.
    fn lock(self: &Rc<Self>) -> Result<bool> {
        if self.no_global_services {
            bail!("session locking is disabled by --no-global-services");
        }
        let session = self.lock.borrow().clone();
        if let Some(session) = session {
            return Ok(session.request_lock());
        }
        for island in self.islands.borrow().values() {
            island.close();
        }

        let auth_sender = self.auth_sender.clone();
        // Only this session can submit. A queued request from a retired
        // session may still be waiting behind a blocked PAM module.
        let submit: LockSubmitAction =
            Rc::new(move |request| auth_sender.force_send(request).is_ok());

        let power: LockPowerAction = Rc::new(move |action, respond_to| {
            thread::spawn(move || {
                let result = system::request_power(action).map_err(|error| format!("{error:#}"));
                let _ = respond_to.send_blocking(result);
            });
        });

        let weak = Rc::downgrade(self);
        let on_ended = Rc::new(move |session: &LockSession, relock| {
            if let Some(controller) = weak.upgrade() {
                let removed = controller
                    .lock
                    .borrow_mut()
                    .take_if(|current| std::ptr::eq(current.as_ref(), session));
                if removed.is_none() {
                    return;
                }
                // The compositor blanked these while locked; force a recommit.
                for island in controller.islands.borrow().values() {
                    island.recomposite();
                }
                if relock && let Err(error) = controller.lock() {
                    error!("could not re-lock the session after native teardown: {error:#}");
                }
            }
        });

        // Tracks the compositor's own view of the lock, not this function's
        // intent: `LockedHint` is only truthful if it follows the `locked`
        // and `unlocked` signals rather than the request that triggered them.
        let logind_sender = self.logind_sender.clone();
        let state_changed: LockStateAction = Rc::new(move |locked: bool| {
            if logind_sender
                .try_send(LogindCommand::SetLockedHint(locked))
                .is_err()
            {
                debug!("the logind bridge is gone; LockedHint stays stale");
            }
        });

        let config = self.config.borrow();
        let system = self.system.borrow().snapshot().clone();
        let weather = self.weather.borrow().clone();
        let session = LockSession::new(
            &self.application,
            config.shell.scale,
            &system,
            weather.as_ref(),
            LockAnimation {
                enabled: self.animations,
                duration_ms: crate::ui::motion::auxiliary_duration_ms(
                    config.shell.motion,
                    self.animations,
                    config.shell.animation_ms,
                    280,
                ),
            },
            config.icons.style,
            LockActions {
                submit,
                power,
                ended: on_ended,
                state_changed,
            },
        );
        drop(config);

        *self.lock.borrow_mut() = Some(session.clone());
        if !session.start() {
            bail!("the compositor refused to lock the session");
        }
        Ok(true)
    }

    fn unlock(&self) -> bool {
        let session = self.lock.borrow().clone();
        if let Some(session) = session {
            session.force_unlock();
            true
        } else {
            false
        }
    }

    fn current_osd_value(&self, kind: OsdKind) -> u8 {
        match kind {
            OsdKind::Volume => self
                .system
                .borrow()
                .snapshot()
                .audio
                .map_or(0, |audio| audio.percent),
            OsdKind::Brightness => self
                .system
                .borrow()
                .snapshot()
                .brightness
                .as_ref()
                .map_or(0, |brightness| brightness.percent),
            OsdKind::Workspace => self
                .hyprland
                .borrow()
                .focused_monitor()
                .map_or(0, |monitor| monitor.active_workspace.id.clamp(0, 100) as u8),
        }
    }

    fn target_islands(&self, target: &MonitorTarget) -> Result<Vec<Rc<IslandWindow>>> {
        self.popup_target_islands(target, None)
    }

    /// Automatic feedback follows notification routing, with its source output
    /// as the preferred target. Explicit IPC monitor overrides bypass this.
    fn osd_target_islands(&self, target: &MonitorTarget) -> Result<Vec<Rc<IslandWindow>>> {
        let urgency = self
            .config
            .borrow()
            .osd
            .follow_notifications
            .then_some(Urgency::Normal);
        self.popup_target_islands(target, urgency)
    }

    fn popup_target_islands(
        &self,
        target: &MonitorTarget,
        urgency: Option<Urgency>,
    ) -> Result<Vec<Rc<IslandWindow>>> {
        let config = self.config.borrow();
        let snapshot = self.hyprland.borrow();
        let islands = self.islands.borrow();
        let names = routing::target_names(
            &snapshot,
            &islands,
            target,
            urgency.map(|urgency| (&config.notifications, urgency)),
        )?;
        Ok(names
            .iter()
            .filter_map(|name| islands.get(name).cloned())
            .collect())
    }

    fn reload_config(self: &Rc<Self>) -> Result<()> {
        if self.lock.borrow().is_some() {
            bail!("cannot reload while the session is locked");
        }
        let config = AppConfig::load(&self.config_path)?;
        let mut theme_config = config.theme.clone();
        if let Some(theme_override) = theme::load_override()? {
            theme::apply_override(&mut theme_config, theme_override);
        }
        let weather_changed = {
            let previous = self.config.borrow();
            previous.weather.provider != config.weather.provider
                || previous.weather.city != config.weather.city
        };
        if weather_changed {
            let generation = self.weather_generation.next();
            self.weather.borrow_mut().take();
            if let Some(poller) = &self.weather_listener {
                poller.reconfigure(
                    generation,
                    config.weather.provider,
                    config.weather.city.clone(),
                );
            }
        }
        let tray_subscription = self
            .tray_runtime
            .borrow_mut()
            .configure(config.tray.enabled, &mut self.tray.borrow_mut());
        if let Some((generation, receiver)) = tray_subscription {
            self.attach_tray(receiver, generation);
        }
        *self.config.borrow_mut() = config;
        *self.theme_config.borrow_mut() = theme_config.clone();
        let transient: Vec<_> = self
            .notification_epochs
            .borrow()
            .live
            .values()
            .filter(|notification| notification.transient)
            .map(Notification::identity)
            .collect();
        for target in transient {
            self.dismiss_notification(target);
        }
        self.trim_notification_history();
        // Rebuilding the surfaces hides popups, but does not close protocol
        // records or invalidate the actions of retained history.
        self.notification_epochs.borrow_mut().clear_presentations();
        ui::reload_user_styles(
            &self.user_css_provider,
            &crate::config::colors_css_path(&self.config_path),
        );
        for island in self.islands.borrow_mut().drain().map(|(_, island)| island) {
            island.destroy();
        }
        self.reconcile_monitors();
        self.generate_theme(theme_config);
        Ok(())
    }

    async fn set_theme(
        &self,
        config: ThemeConfig,
        persist: bool,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<()> {
        if persist {
            self.commit_theme(config, ThemeCommitAction::Save, lifetime)
                .await?;
        } else {
            *self.theme_config.borrow_mut() = config.clone();
            self.generate_theme(config);
        }
        Ok(())
    }

    async fn commit_theme(
        &self,
        config: ThemeConfig,
        action: ThemeCommitAction,
        lifetime: Option<&RequestLifetime>,
    ) -> Result<()> {
        let (reply, result) = async_channel::bounded(1);
        self.queue_theme(
            config,
            Some(ThemeCommit {
                action,
                reply,
                lifetime: lifetime.cloned(),
            }),
        );
        result.recv().await?
    }

    fn generate_theme(&self, config: ThemeConfig) {
        self.queue_theme(config, None);
    }

    fn queue_theme(&self, config: ThemeConfig, commit: Option<ThemeCommit>) {
        let requires_gtk_thread = matches!(config.engine, PaletteEngine::Gtk);
        let generation = self.theme_generation.next();
        self.theme_pending.set(true);
        self.theme_commit_pending.set(commit.is_some());
        self.theme_last_error.borrow_mut().take();
        let sender = self.theme_sender.clone();
        let generate_result = move || {
            let palette = theme::generate(&config);
            let _ = sender.send_blocking(ThemeResult {
                generation,
                palette,
                config,
                commit,
            });
        };
        if requires_gtk_thread {
            generate_result();
        } else {
            thread::spawn(generate_result);
        }
    }

    fn reconcile_monitors(self: &Rc<Self>) {
        let Some(display) = gdk::Display::default() else {
            warn!("no GDK display is available");
            return;
        };
        let model = display.monitors();
        let app_config = self.config.borrow().clone();
        let shell_config = app_config.shell.clone();
        let mut available = HashSet::new();

        for index in 0..model.n_items() {
            let Some(monitor) = model.item(index).and_downcast::<gdk::Monitor>() else {
                continue;
            };
            let Some(connector) = monitor.connector().map(|value| value.to_string()) else {
                warn!("ignoring output without a connector name");
                continue;
            };
            available.insert(connector.clone());
            if !shell_config.shows_on(&connector) || self.islands.borrow().contains_key(&connector)
            {
                continue;
            }

            let weak = Rc::downgrade(self);
            let switch_workspace = Rc::new(move |monitor: &str, workspace: i64| {
                let monitor = monitor.to_owned();
                let dispatch_monitor = monitor.clone();
                thread::spawn(move || {
                    if let Err(error) = hyprland::switch_workspace(&dispatch_monitor, workspace) {
                        warn!("failed to switch workspace: {error:#}");
                    }
                });
                if let Some(controller) = weak.upgrade() {
                    let percent = workspace.clamp(0, 100) as u8;
                    match controller.osd_target_islands(&MonitorTarget::Named(monitor)) {
                        Ok(islands) => {
                            for island in islands {
                                island.show_osd(OsdState {
                                    kind: OsdKind::Workspace,
                                    value: percent,
                                    muted: false,
                                    timeout_ms: 900,
                                });
                            }
                        }
                        Err(error) => warn!("cannot show workspace OSD: {error:#}"),
                    }
                }
            });

            let weak = Rc::downgrade(self);
            let set_volume = Rc::new(move |value: u8| {
                if let Some(controller) = weak.upgrade() {
                    controller.pending_volume.set(Some(value));
                    let weak = Rc::downgrade(&controller);
                    glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
                        if let Some(controller) = weak.upgrade()
                            && controller.pending_volume.get() == Some(value)
                        {
                            controller.pending_volume.set(None);
                        }
                    });
                }
                if let Some(controller) = weak.upgrade() {
                    let _ = controller
                        .audio_mutation_sender
                        .try_send(system::AudioMutation::SetVolume(value));
                }
            });
            let weak = Rc::downgrade(self);
            let toggle_mute = Rc::new(move || {
                if let Some(controller) = weak.upgrade() {
                    let _ = controller
                        .audio_mutation_sender
                        .try_send(system::AudioMutation::ToggleMute);
                }
            });
            let weak = Rc::downgrade(self);
            let search = Rc::new(move |change: tarragon::SearchChange| {
                if let Some(controller) = weak.upgrade() {
                    change
                        .clone()
                        .apply(&mut controller.tarragon_search.borrow_mut());
                    let _ = controller
                        .tarragon_sender
                        .try_send(TarragonCommand::Search(change));
                }
            });
            let tarragon_sender = self.tarragon_sender.clone();
            let weak = Rc::downgrade(self);
            let select = Rc::new(move |selection| {
                if let Err(error) = tarragon_sender.try_send(TarragonCommand::Select(selection))
                    && let TarragonCommand::Select(selection) = error.into_inner()
                    && let Some(controller) = weak.upgrade()
                    && let Some(island) = controller
                        .islands
                        .borrow()
                        .values()
                        .find(|island| island.owns_tarragon_selection(selection.owner))
                {
                    island.update_tarragon_selection(
                        selection.owner,
                        false,
                        "TarraGon transport stopped",
                    );
                }
            });
            let tarragon_sender = self.tarragon_sender.clone();
            let tarragon_status = Rc::new(move || {
                let _ = tarragon_sender.try_send(TarragonCommand::Status);
            });
            let tarragon_sender = self.tarragon_sender.clone();
            let tarragon_reload = Rc::new(move || {
                let _ = tarragon_sender.try_send(TarragonCommand::Reload);
            });
            let preview_sender = self.preview_sender.clone();
            let preview_monitor = connector.clone();
            let load_preview = Rc::new(move |generation: u64, path: String, image_size| {
                let _ = preview_sender.try_send(PreviewRequest {
                    image_size,
                    monitor: preview_monitor.clone(),
                    generation,
                    path: PathBuf::from(path),
                });
            });
            let media_play_pause = Rc::new(move |service: String| {
                thread::spawn(move || {
                    if let Err(error) = media::play_pause(&service) {
                        warn!("failed to toggle media playback: {error:#}");
                    }
                });
            });
            let media_next = Rc::new(move |service: String| {
                thread::spawn(move || {
                    if let Err(error) = media::next(&service) {
                        warn!("failed to skip to the next track: {error:#}");
                    }
                });
            });
            let media_previous = Rc::new(move |service: String| {
                thread::spawn(move || {
                    if let Err(error) = media::previous(&service) {
                        warn!("failed to skip to the previous track: {error:#}");
                    }
                });
            });
            let weak = Rc::downgrade(self);
            let notification_expired = Rc::new(move |id: u32, epoch: u64| {
                if let Some(controller) = weak.upgrade() {
                    controller.notification_expired(id, epoch);
                }
            });
            let weak = Rc::downgrade(self);
            let notification_dismiss =
                Rc::new(move |target: crate::state::NotificationIdentity| {
                    if let Some(controller) = weak.upgrade() {
                        controller.dismiss_notification(target);
                    }
                });
            let weak = Rc::downgrade(self);
            let notification_invoke = Rc::new(
                move |target: crate::state::NotificationIdentity, action_key: String| {
                    if let Some(controller) = weak.upgrade() {
                        controller.invoke_notification_action(target, action_key);
                    }
                },
            );
            let weak = Rc::downgrade(self);
            let notification_clear_all = Rc::new(move || {
                if let Some(controller) = weak.upgrade() {
                    controller.clear_notification_history();
                }
            });
            let weak = Rc::downgrade(self);
            let notification_inhibit = Rc::new(move |active: bool| {
                if let Some(controller) = weak.upgrade() {
                    let inhibition = if active {
                        NotificationInhibition::Indefinite
                    } else {
                        NotificationInhibition::Off
                    };
                    controller.set_notification_inhibition(inhibition);
                }
            });
            let tray_activate = Rc::new(
                move |service: String, object_path: String, x: i32, y: i32| {
                    thread::spawn(move || {
                        if let Err(error) = tray::activate(&service, &object_path, x, y) {
                            warn!("failed to activate tray item: {error:#}");
                        }
                    });
                },
            );
            let tray_secondary_activate = Rc::new(
                move |service: String, object_path: String, x: i32, y: i32| {
                    thread::spawn(move || {
                        if let Err(error) = tray::secondary_activate(&service, &object_path, x, y) {
                            warn!("failed to secondary-activate tray item: {error:#}");
                        }
                    });
                },
            );
            let tray_context_menu = Rc::new(
                move |service: String, object_path: String, x: i32, y: i32| {
                    thread::spawn(move || {
                        if let Err(error) = tray::context_menu(&service, &object_path, x, y) {
                            warn!("failed to open tray item context menu: {error:#}");
                        }
                    });
                },
            );
            let tray_scroll = Rc::new(
                move |service: String, object_path: String, delta: i32, horizontal: bool| {
                    thread::spawn(move || {
                        if let Err(error) = tray::scroll(&service, &object_path, delta, horizontal)
                        {
                            warn!("failed to scroll tray item: {error:#}");
                        }
                    });
                },
            );
            let tray_menu_event = Rc::new(move |service: String, menu_path: String, id: i32| {
                thread::spawn(move || {
                    if let Err(error) = tray::menu_event(&service, &menu_path, id, "clicked") {
                        warn!("failed to send tray menu event: {error:#}");
                    }
                });
            });
            let island = IslandWindow::new(
                &self.application,
                &monitor,
                connector.clone(),
                &app_config,
                IslandActions {
                    switch_workspace,
                    set_volume,
                    toggle_mute,
                    search,
                    select,
                    tarragon_status,
                    tarragon_reload,
                    load_preview,
                    media_play_pause,
                    media_next,
                    media_previous,
                    notification_expired,
                    notification_dismiss,
                    notification_invoke,
                    notification_clear_all,
                    notification_inhibit,
                    tray_activate,
                    tray_secondary_activate,
                    tray_context_menu,
                    tray_scroll,
                    tray_menu_event,
                },
                self.animations,
            );
            island.update_hyprland(&self.hyprland.borrow());
            island.update_system(self.system.borrow().snapshot());
            island.update_media(self.media.borrow().as_ref());
            island.update_weather(self.weather.borrow().as_ref());
            island.update_tray(self.tray.borrow().as_slice());
            island.update_phones(self.phones.borrow().as_slice());
            island.update_visualizer(*self.visualizer.borrow());
            island.update_palette();
            island.update_tarragon_connection(
                self.tarragon_connected.get(),
                self.tarragon_connection_error.borrow().as_deref(),
            );
            if let Some(snapshot) = self.tarragon_snapshot.borrow().as_ref() {
                island.update_tarragon_results(snapshot);
            }
            if let Some(status) = self.tarragon_status.borrow().as_ref() {
                island.update_tarragon_status(status);
            }
            island.update_notification_history(self.notifications.borrow().as_slice());
            let now = SystemTime::now();
            let inhibition = self.notification_inhibition_at(now);
            island.update_notification_inhibition(inhibition.active(), inhibition.remaining(now));
            self.islands.borrow_mut().insert(connector, island);
        }

        let to_remove: Vec<_> = self
            .islands
            .borrow()
            .keys()
            .filter(|name| !available.contains(*name) || !shell_config.shows_on(name))
            .cloned()
            .collect();
        for name in to_remove {
            if let Some(island) = self.islands.borrow_mut().remove(&name) {
                island.destroy();
            }
        }
        for requested in shell_config
            .monitors
            .iter()
            .filter(|name| name.as_str() != "*")
        {
            if !available.contains(requested) {
                warn!("configured monitor `{requested}` is not connected");
            }
        }
        for island in self.islands.borrow().values() {
            island.update_shell_config(&shell_config, self.animations);
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.notification_epochs.get_mut().clear_presentations();
        // Never unlock on teardown: ext-session-lock-v1 must remain fail-locked.
        if let Some(session) = self.lock.get_mut().as_ref() {
            session.cancel_auth();
        }
        self.tarragon_sender.close();
        self.preview_sender.close();
        self.auth_sender.close();
        self.logind_sender.close();
        if let Some(listener) = self.tarragon_listener.take() {
            let _ = listener.join();
        }
        if let Some(listener) = self.preview_listener.take() {
            let _ = listener.join();
        }
        if let Some(listener) = self.logind_listener.take() {
            let _ = listener.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn isolated_theme_test_runtime() -> PathBuf {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        assert_eq!(
            config::state_dir().unwrap(),
            runtime.join("state/mithshell")
        );
        assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("broadway"));
        assert_eq!(
            std::env::var("MITHSHELL_PRIVATE_NOTIFICATION_BUS").as_deref(),
            Ok("1")
        );
        runtime
    }

    #[test]
    #[ignore = "requires isolated GTK and XDG state; run scripts/run-ui-regressions-gtk.py"]
    fn daemon_activation_returns_malformed_theme_state_error() {
        use std::{fs, io::Write};

        let runtime = isolated_theme_test_runtime();
        let state = config::state_dir().unwrap();
        fs::create_dir_all(&state).unwrap();
        let override_path = state.join("theme.toml");
        fs::File::create_new(&override_path)
            .unwrap()
            .write_all(b"mode = [")
            .unwrap();
        let result = run_daemon(
            runtime.join("startup-test/control.sock"),
            Some(runtime.join("startup-test/config.toml")),
            false,
            None,
            true,
        );
        fs::remove_file(&override_path).unwrap();
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("failed to start mithshell"), "{error}");
        assert!(
            error.contains(&format!("failed to parse {}", override_path.display())),
            "{error}"
        );
    }

    #[test]
    #[ignore = "requires isolated GTK and XDG state; run scripts/run-ui-regressions-gtk.py"]
    fn theme_override_save_and_reset_require_successful_generation() {
        use crate::config::{ThemeMode, ThemeSource};
        use std::{
            fs,
            io::{Read, Write},
            os::unix::{fs::PermissionsExt, net::UnixStream},
        };

        let directory = isolated_theme_test_runtime().join("theme-reset-test");
        fs::create_dir(&directory).unwrap();
        let config_path = directory.join("config.toml");
        let override_path = config::state_dir().unwrap().join("theme.toml");
        assert!(!override_path.exists());
        let mut override_theme = theme::ThemeOverride {
            source: ThemeSource::Color {
                value: "#8aadf4".into(),
            },
            mode: ThemeMode::Dark,
        };
        theme::persist(&override_theme).unwrap();
        fs::set_permissions(&override_path, fs::Permissions::from_mode(0o600)).unwrap();
        let original = fs::read_to_string(&override_path).unwrap();
        let mut reader = fs::File::open(&override_path).unwrap();
        override_theme.mode = ThemeMode::Light;
        theme::persist(&override_theme).unwrap();
        let mode = fs::metadata(&override_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let reference = override_path.with_file_name("default-mode");
        fs::write(&reference, "").unwrap();
        let palette = theme::generate(&AppConfig::default().theme).unwrap();
        let palette_path = theme::export_palette(&palette).unwrap();
        assert_eq!(
            fs::metadata(&palette_path).unwrap().permissions(),
            fs::metadata(&reference).unwrap().permissions()
        );
        fs::remove_file(palette_path).unwrap();
        fs::remove_file(reference).unwrap();
        let persisted = fs::read_to_string(&override_path).unwrap();
        let mut previous = String::new();
        reader.read_to_string(&mut previous).unwrap();
        assert_eq!(previous, original);
        assert_ne!(persisted, original);

        gtk::init().unwrap();
        let application = Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
        let socket = directory.join("control.sock");
        let controller = Controller::new(
            &application,
            config_path.clone(),
            AppConfig::load(&config_path).unwrap(),
            ipc::bind_runtime_socket(&socket).unwrap(),
            false,
            None,
            true,
            isolated_startup_hooks(),
        )
        .unwrap();

        let context = glib::MainContext::default();
        let run = |command| {
            let socket = socket.clone();
            context
                .block_on(gio::spawn_blocking(move || {
                    ipc::send(&socket, &ipc::Request::new(command)).unwrap()
                }))
                .unwrap()
        };
        let active_config = controller.theme_config.borrow().clone();
        controller.generate_theme(active_config);
        while controller.theme_pending.get() {
            context.iteration(true);
        }
        let active_palette = run(IpcCommand::ThemeCurrent);
        assert_eq!(active_palette.data.as_ref().unwrap()["source"], "#8aadf4");
        let set_image = |source| IpcCommand::ThemeSet {
            source,
            mode: Some(ThemeMode::Light),
            persist: true,
        };
        let save_mode = |mode| IpcCommand::ThemeMode {
            mode,
            persist: true,
        };
        let missing_image = ThemeSource::Image {
            path: directory.join("missing.png"),
        };
        let response = run(set_image(missing_image.clone()));
        assert!(!response.ok);
        assert!(response.message.contains("failed to read theme image"));
        assert_eq!(fs::read_to_string(&override_path).unwrap(), persisted);
        assert_eq!(run(IpcCommand::ThemeCurrent), active_palette);
        assert_eq!(
            controller.theme_config.borrow().source,
            override_theme.source
        );

        fs::write(&config_path, "[theme\n").unwrap();
        let response = run(IpcCommand::ThemeReset);
        assert!(!response.ok);
        assert!(response.message.contains("failed to parse"));
        assert_eq!(fs::read_to_string(&override_path).unwrap(), persisted);
        assert_eq!(run(IpcCommand::ThemeCurrent), active_palette);

        let mut base = AppConfig::default();
        base.theme.source = missing_image;
        fs::write(&config_path, toml::to_string(&base).unwrap()).unwrap();
        let response = run(IpcCommand::ThemeReset);
        assert!(!response.ok);
        assert!(response.message.contains("failed to read theme image"));
        assert_eq!(fs::read_to_string(&override_path).unwrap(), persisted);
        assert_eq!(run(IpcCommand::ThemeCurrent), active_palette);
        assert_eq!(controller.theme_config.borrow().mode, override_theme.mode);

        fs::write(&config_path, "").unwrap();
        let lifetime_socket = directory.join("lifetime.sock");
        let (send_request, requests) = async_channel::bounded(1);
        ipc::start_server(
            ipc::bind_runtime_socket(&lifetime_socket).unwrap(),
            send_request,
        )
        .unwrap();
        for (command, expire) in [
            (save_mode(ThemeMode::Dark), true),
            (IpcCommand::ThemeReset, false),
        ] {
            let mut client = UnixStream::connect(&lifetime_socket).unwrap();
            let mut wire = serde_json::to_value(ipc::Request::new(command)).unwrap();
            let deadline = expire.then(|| glib::monotonic_time() + 1_000_000);
            if let Some(deadline) = deadline {
                wire["deadline_monotonic_us"] = deadline.into();
            }
            writeln!(client, "{wire}").unwrap();
            context.block_on(async {
                let incoming = requests.recv().await.unwrap();
                let mut dispatch = std::pin::pin!(incoming.dispatch(async |command, lifetime| {
                    let response = controller.handle_command(command, Some(lifetime)).await;
                    assert_eq!(
                        response,
                        Response::error("theme request expired or disconnected before commit")
                    );
                    response
                }));
                assert!(futures_util::poll!(dispatch.as_mut()).is_pending());
                // Ensure generation completes on GTK only after the request is invalid.
                if let Some(deadline) = deadline {
                    let remaining = (deadline - glib::monotonic_time()).max(0) as u64;
                    thread::sleep(Duration::from_micros(remaining));
                } else {
                    drop(client);
                }
                dispatch.await;
            });
            assert_eq!(fs::read_to_string(&override_path).unwrap(), persisted);
            assert_eq!(run(IpcCommand::ThemeCurrent), active_palette);
            assert_eq!(controller.theme_config.borrow().mode, override_theme.mode);
        }

        context.block_on(async {
            let mut reset = std::pin::pin!(controller.handle_command(IpcCommand::ThemeReset, None));
            assert!(futures_util::poll!(reset.as_mut()).is_pending());
            assert!(
                controller
                    .handle_command(save_mode(ThemeMode::Dark), None)
                    .await
                    .ok
            );
            let response = reset.await;
            assert_eq!(response, Response::error("theme change superseded"));
        });
        assert_eq!(
            theme::load_override().unwrap().unwrap().mode,
            ThemeMode::Dark
        );
        assert!(run(IpcCommand::ThemeReset).ok);
        assert!(!override_path.exists());
        let default_palette = run(IpcCommand::ThemeCurrent);
        assert_eq!(
            default_palette.data,
            Some(serde_json::to_value(palette).unwrap())
        );

        fs::create_dir(&override_path).unwrap();
        let response = run(save_mode(ThemeMode::Light));
        assert!(!response.ok);
        assert!(response.message.contains("failed to publish"));
        assert_eq!(run(IpcCommand::ThemeCurrent), default_palette);
        assert_eq!(controller.theme_config.borrow().mode, ThemeMode::Dark);
        fs::remove_dir(&override_path).unwrap();

        let wallpaper = directory.join("wallpaper.png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([250, 35, 42]))
            .save(&wallpaper)
            .unwrap();
        let image_source = ThemeSource::Image {
            path: wallpaper.clone(),
        };
        assert!(run(set_image(image_source.clone())).ok);
        assert_eq!(
            theme::load_override().unwrap().unwrap().source,
            image_source
        );
        assert_eq!(run(IpcCommand::ThemeCurrent).data.unwrap()["mode"], "light");
        assert!(run(save_mode(ThemeMode::Dark)).ok);
        let saved = fs::read_to_string(&override_path).unwrap();
        let saved_palette = run(IpcCommand::ThemeCurrent);
        assert_eq!(saved_palette.data.as_ref().unwrap()["mode"], "dark");
        assert_eq!(
            theme::load_override().unwrap().unwrap().mode,
            ThemeMode::Dark
        );

        fs::remove_file(wallpaper).unwrap();
        let response = run(save_mode(ThemeMode::Light));
        assert!(!response.ok);
        assert!(response.message.contains("failed to read theme image"));
        assert_eq!(fs::read_to_string(&override_path).unwrap(), saved);
        assert_eq!(run(IpcCommand::ThemeCurrent), saved_palette);
        assert_eq!(controller.theme_config.borrow().mode, ThemeMode::Dark);

        fs::write(&config_path, "[theme]\nengine = 'gtk'\n").unwrap();
        assert!(run(IpcCommand::ThemeReset).ok);
        context.block_on(async {
            let mut save =
                std::pin::pin!(controller.handle_command(save_mode(ThemeMode::Light), None));
            assert!(futures_util::poll!(save.as_mut()).is_pending());
            controller.regenerate_gtk_palette();
            assert!(controller.gtk_refresh_deferred.get());
            assert!(save.await.ok);
        });
        assert!(!controller.gtk_refresh_deferred.get());
        assert_eq!(
            theme::load_override().unwrap().unwrap().mode,
            ThemeMode::Light
        );
        theme::clear_override().unwrap();
    }

    static TRAY_FACTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TARRAGON_FACTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static NOTIFICATION_FACTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static LOGIND_FACTORY_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn tray_false_true_false_clears_cache_and_rejects_queued_snapshots() {
        static STARTS: AtomicUsize = AtomicUsize::new(0);
        fn factory(sender: Sender<Vec<TrayItem>>) -> tray::Listener {
            STARTS.fetch_add(1, Ordering::SeqCst);
            sender.try_send(Vec::new()).unwrap();
            tray::Listener::spawn(move |_, stopped| {
                let _ = stopped.recv_blocking();
            })
        }
        let mut runtime = TrayRuntime {
            listener: None,
            generation: 0,
            allowed: true,
            factory,
        };
        let mut cached = Vec::new();
        assert!(runtime.configure(false, &mut cached).is_none());
        let (old, queued) = runtime.configure(true, &mut cached).unwrap();
        cached.push(TrayItem {
            key: "old".into(),
            service: "old".into(),
            object_path: "/old".into(),
            id: "old".into(),
            title: "old".into(),
            tooltip: None,
            icon: crate::state::TrayIcon::None,
            status: crate::state::TrayStatus::Active,
            item_is_menu: false,
            menu_path: None,
        });
        assert!(runtime.accepts(old));
        assert!(runtime.configure(true, &mut cached).is_none());
        assert_eq!(
            cached.len(),
            1,
            "unchanged reload preserves current snapshot"
        );
        assert_eq!(STARTS.load(Ordering::SeqCst), 1);
        runtime.configure(false, &mut cached);
        assert!(cached.is_empty(), "disabled tray must not replay its cache");
        assert!(queued.try_recv().is_ok(), "simulate an old queued snapshot");
        assert!(!runtime.accepts(old));
        let (new, _) = runtime.configure(true, &mut cached).unwrap();
        assert!(!runtime.accepts(old));
        assert!(runtime.accepts(new));
        runtime.configure(false, &mut cached);
        runtime.allowed = false;
        assert!(
            runtime.configure(true, &mut cached).is_none(),
            "isolation must survive reload"
        );
    }

    fn spy_tray(_: Sender<Vec<TrayItem>>) -> tray::Listener {
        TRAY_FACTORY_CALLS.fetch_add(1, Ordering::SeqCst);
        tray::Listener::spawn(|_, _| {})
    }

    fn spy_tarragon(_: Sender<TarragonEvent>) -> (Sender<TarragonCommand>, thread::JoinHandle<()>) {
        TARRAGON_FACTORY_CALLS.fetch_add(1, Ordering::SeqCst);
        (closed_sender(), idle_worker())
    }

    fn spy_notifications(
        _: Sender<NotificationEvent>,
    ) -> (Sender<NotificationCommand>, thread::JoinHandle<()>) {
        NOTIFICATION_FACTORY_CALLS.fetch_add(1, Ordering::SeqCst);
        (closed_sender(), idle_worker())
    }

    fn spy_logind(_: Sender<LogindEvent>) -> (Sender<LogindCommand>, thread::JoinHandle<()>) {
        LOGIND_FACTORY_CALLS.fetch_add(1, Ordering::SeqCst);
        (closed_sender(), idle_worker())
    }

    fn isolated_startup_hooks() -> StartupHooks {
        StartupHooks {
            skip_passive_workers: true,
            tray: spy_tray,
            tarragon: spy_tarragon,
            notifications: spy_notifications,
            logind: spy_logind,
        }
    }

    fn reset_factory_calls() {
        for calls in [
            &TRAY_FACTORY_CALLS,
            &TARRAGON_FACTORY_CALLS,
            &NOTIFICATION_FACTORY_CALLS,
            &LOGIND_FACTORY_CALLS,
        ] {
            calls.store(0, Ordering::SeqCst);
        }
    }

    #[test]
    fn no_global_services_disables_all_shared_startup_workers() {
        assert_eq!(
            StartupServices::for_daemon(true),
            StartupServices {
                notifications: false,
                logind: false,
                tarragon: false,
                tray: false,
            }
        );
    }

    #[test]
    fn ordinary_daemon_keeps_shared_startup_workers_enabled() {
        assert_eq!(
            StartupServices::for_daemon(false),
            StartupServices {
                notifications: true,
                logind: true,
                tarragon: true,
                tray: true,
            }
        );
    }

    #[test]
    #[ignore = "requires an isolated GTK display; run scripts/run-ui-regressions-gtk.py"]
    fn controller_new_isolates_global_workers_and_refuses_lock() {
        reset_factory_calls();
        gtk::init().expect("run this test under a private GTK display");
        let application = Application::builder()
            .application_id("dev.mithrel.mithshell.test-isolation")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let socket = std::env::current_dir()
            .unwrap()
            .join("target/tmp/controller-new-isolation.sock");
        let _ = std::fs::remove_file(&socket);
        let config_path = std::env::current_dir()
            .unwrap()
            .join("target/tmp/controller-new-isolation.toml");
        let controller = Controller::new(
            &application,
            config_path,
            AppConfig::default(),
            ipc::bind_runtime_socket(&socket).unwrap(),
            false,
            None,
            true,
            isolated_startup_hooks(),
        )
        .expect("isolated Controller::new should not require shared services");

        assert_eq!(TRAY_FACTORY_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(TARRAGON_FACTORY_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(NOTIFICATION_FACTORY_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(LOGIND_FACTORY_CALLS.load(Ordering::SeqCst), 0);
        assert!(controller.tarragon_sender.is_closed());
        assert!(controller.notification_command_sender.is_closed());
        assert!(controller.logind_sender.is_closed());

        let response = controller
            .handle_command(IpcCommand::Lock, None)
            .now_or_never()
            .unwrap();
        assert!(!response.ok);
        assert_eq!(
            response.message,
            "session locking is disabled by --no-global-services"
        );
        assert!(controller.lock().is_err());
        drop(controller);
        let _ = std::fs::remove_file(socket);
    }

    #[test]
    fn notification_epochs_reject_replaced_and_duplicate_expiry() {
        let mut registry = NotificationEpochRegistry::default();
        let (first, replacing) = registry.register(42);
        assert!(!replacing);
        let (replacement, replacing) = registry.register(42);
        assert!(replacing);
        assert!(!registry.expire(42, first));
        assert!(registry.expire(42, replacement));
        assert!(!registry.expire(42, replacement));
    }

    #[test]
    #[ignore = "requires an isolated GTK display; run scripts/run-ui-regressions-gtk.py"]
    fn osd_ipc_and_audio_follow_notification_routing_and_explicit_overrides() {
        use crate::{
            config::FullscreenStrategy,
            state::{AudioState, HyprlandMonitor, WorkspaceRef},
        };

        gtk::init().unwrap();
        let application = Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
        application.connect_activate(|_| {});
        application.register(None::<&gio::Cancellable>).unwrap();
        let directory = std::env::current_dir()
            .unwrap()
            .join("target/tmp")
            .join(format!("osd-routing-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut config = AppConfig::default();
        config.shell.monitors = vec!["osd-test-no-output".into()];
        let controller = Controller::new(
            &application,
            directory.join("config.toml"),
            config.clone(),
            ipc::bind_runtime_socket(&directory.join("control.sock")).unwrap(),
            false,
            None,
            true,
            isolated_startup_hooks(),
        )
        .unwrap();
        let monitor = gdk::Display::default()
            .unwrap()
            .monitors()
            .item(0)
            .and_downcast::<gdk::Monitor>()
            .unwrap();
        let snapshot = HyprlandSnapshot {
            monitors: [(1, "DP-1"), (2, "DP-2"), (3, "DP-3")]
                .into_iter()
                .map(|(id, name)| HyprlandMonitor {
                    id,
                    name: name.into(),
                    focused: id == 1,
                    fullscreen: id == 1,
                    active_workspace: WorkspaceRef::default(),
                    special_workspace: WorkspaceRef::default(),
                })
                .collect(),
            ..HyprlandSnapshot::default()
        };
        for output in &snapshot.monitors {
            let island = IslandWindow::test_notification_window(
                &application,
                &monitor,
                &output.name,
                &config,
                Rc::new(|_, _| {}),
                Rc::new(|_| {}),
                Rc::new(|_, _| {}),
            );
            island.update_hyprland(&snapshot);
            controller
                .islands
                .borrow_mut()
                .insert(output.name.clone(), island);
        }
        *controller.hyprland.borrow_mut() = snapshot;
        let active_outputs = || {
            let mut names: Vec<_> = controller
                .islands
                .borrow()
                .iter()
                .filter(|(_, island)| island.debug_state()["view"] == "osd")
                .map(|(name, _)| name.clone())
                .collect();
            names.sort();
            names
        };
        let close = || {
            assert!(
                controller
                    .handle_command(
                        IpcCommand::Close {
                            monitor: MonitorTarget::All
                        },
                        None
                    )
                    .now_or_never()
                    .unwrap()
                    .ok
            );
        };
        let show = |kind, monitor| {
            controller
                .handle_command(
                    IpcCommand::Osd {
                        monitor,
                        kind,
                        value: Some(43),
                        timeout_ms: 60_000,
                    },
                    None,
                )
                .now_or_never()
                .unwrap()
        };
        for kind in [OsdKind::Volume, OsdKind::Brightness, OsdKind::Workspace] {
            assert!(show(kind, MonitorTarget::Focused).ok);
            assert_eq!(active_outputs(), ["DP-2"]);
            close();
        }
        controller
            .config
            .borrow_mut()
            .notifications
            .fallback_monitors = vec!["DP-3".into()];
        assert!(show(OsdKind::Brightness, MonitorTarget::Focused).ok);
        assert_eq!(active_outputs(), ["DP-3"]);
        close();
        assert!(show(OsdKind::Volume, MonitorTarget::Named("DP-1".into())).ok);
        assert_eq!(active_outputs(), ["DP-1"]);
        close();
        assert!(show(OsdKind::Volume, MonitorTarget::All).ok);
        assert_eq!(active_outputs(), ["DP-1", "DP-2", "DP-3"]);
        close();
        assert!(!show(OsdKind::Volume, MonitorTarget::Named("missing".into())).ok);
        assert!(active_outputs().is_empty());

        let (sender, receiver) = async_channel::unbounded();
        controller.attach_audio(receiver);
        controller
            .config
            .borrow_mut()
            .notifications
            .fullscreen_strategy = FullscreenStrategy::AllNonFullscreen;
        controller.config.borrow_mut().notifications.enabled = false;
        controller.set_notification_inhibition(NotificationInhibition::Indefinite);
        sender
            .send_blocking(AudioState {
                percent: 58,
                muted: false,
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while active_outputs().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "audio OSD not delivered"
            );
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(active_outputs(), ["DP-2", "DP-3"]);
        close();
        controller.config.borrow_mut().osd.follow_notifications = false;
        assert!(show(OsdKind::Volume, MonitorTarget::Focused).ok);
        assert_eq!(active_outputs(), ["DP-1"]);
        close();
        for island in controller
            .islands
            .borrow_mut()
            .drain()
            .map(|(_, island)| island)
        {
            island.destroy();
        }
        drop(controller);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// Real history button -> controller -> worker -> D-Bus regression.
    /// The GTK runner supplies a private dbus-run-session and opt-in marker;
    /// direct execution must do the same. Never contact the desktop daemon.
    #[test]
    #[ignore = "requires isolated GTK and D-Bus; see test source"]
    fn notification_history_actions_reach_dbus_after_popup_timeout() {
        run_notification_bus_regression(NotificationRegression::Actions);
    }

    #[test]
    #[ignore = "requires isolated GTK and D-Bus; run the GTK runner"]
    fn notification_revisions_survive_burst_eviction_and_queued_commands() {
        run_notification_bus_regression(NotificationRegression::Replacements);
    }

    #[test]
    #[ignore = "requires isolated GTK and D-Bus; run the GTK runner"]
    fn notification_reload_reconciles_transients_and_history_bound() {
        run_notification_bus_regression(NotificationRegression::Reload);
    }

    #[test]
    #[ignore = "requires isolated GTK and D-Bus; run the GTK runner"]
    fn notification_toast_overflow_retires_transients_revision_safely() {
        run_notification_bus_regression(NotificationRegression::ToastBounds);
    }

    #[test]
    #[ignore = "requires isolated GTK and D-Bus; run the GTK runner"]
    fn notification_pill_backlog_and_transient_lifetimes_are_bounded() {
        run_notification_bus_regression(NotificationRegression::PillBounds);
    }

    #[test]
    #[ignore = "requires isolated GTK and D-Bus; run the GTK runner"]
    fn notification_unpresented_transients_have_an_independent_lifetime_bound() {
        run_notification_bus_regression(NotificationRegression::UnpresentedBounds);
    }

    #[test]
    #[ignore = "requires isolated GTK and D-Bus; run the GTK runner"]
    fn notification_inhibition_ticks_against_the_actual_deadline() {
        run_notification_bus_regression(NotificationRegression::Inhibition);
    }

    enum NotificationRegression {
        Actions,
        Replacements,
        Reload,
        ToastBounds,
        PillBounds,
        UnpresentedBounds,
        Inhibition,
    }

    #[allow(deprecated)]
    fn run_notification_bus_regression(scenario: NotificationRegression) {
        use std::time::Instant;
        assert_eq!(
            std::env::var("MITHSHELL_PRIVATE_NOTIFICATION_BUS").as_deref(),
            Ok("1")
        );
        gtk::init().unwrap();
        let application = Application::builder()
            .application_id("dev.mithrel.mithshell.notification-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let directory = std::env::current_dir()
            .unwrap()
            .join("target/tmp")
            .join(format!("notification-dbus-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut config = AppConfig::default();
        config.shell.monitors = vec!["notification-test-no-output".into()];
        config.notifications.max_history = 2;
        let controller = Controller::new(
            &application,
            directory.join("config.toml"),
            config,
            ipc::bind_runtime_socket(&directory.join("control.sock")).unwrap(),
            false,
            None,
            false,
            StartupHooks {
                notifications: notifications::start_server,
                ..isolated_startup_hooks()
            },
        )
        .unwrap();
        if matches!(scenario, NotificationRegression::Inhibition) {
            let duration_ms = 50 * 24 * 60 * 60 * 1000;
            assert!(duration_ms > u64::from(u32::MAX));
            let inhibit = |duration_ms| {
                controller
                    .handle_command(IpcCommand::Inhibit { duration_ms }, None)
                    .now_or_never()
                    .unwrap()
                    .ok
            };
            assert!(inhibit(Some(duration_ms)));
            let timed = controller.notification_inhibition.get();
            let NotificationInhibition::Until(deadline) = timed else {
                panic!("50-day inhibition should be active");
            };
            let generation = controller.notification_inhibition_generation.get();
            let before = deadline - Duration::from_millis(1);
            let earlier = deadline - Duration::from_millis(duration_ms);
            for sample in [before, earlier] {
                assert_eq!(
                    controller.tick_notification_inhibition(generation, sample),
                    glib::ControlFlow::Continue
                );
                assert_eq!(controller.notification_inhibition.get(), timed);
            }

            assert!(inhibit(None));
            assert_eq!(controller.notification_inhibition_status()["mode"], "off");
            controller.set_notification_inhibition(timed);
            assert_eq!(
                controller.tick_notification_inhibition(generation, deadline),
                glib::ControlFlow::Break
            );
            assert_eq!(controller.notification_inhibition.get(), timed);
            let current = controller.notification_inhibition_generation.get();
            assert_eq!(
                controller.tick_notification_inhibition(current, deadline),
                glib::ControlFlow::Break
            );
            assert_eq!(
                controller.notification_inhibition_at(earlier),
                NotificationInhibition::Off
            );
            assert!(inhibit(None));
            assert_eq!(
                controller.notification_inhibition_status()["mode"],
                "indefinite"
            );
            return;
        }
        let connection =
            gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>).unwrap();
        let signals = Rc::new(RefCell::new(Vec::<String>::new()));
        let received = signals.clone();
        connection.signal_subscribe(
            None,
            Some("org.freedesktop.Notifications"),
            None,
            Some("/org/freedesktop/Notifications"),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, name, parameters| {
                if name == "ActionInvoked" {
                    let (id, key) = parameters.get::<(u32, String)>().unwrap();
                    received.borrow_mut().push(format!("action:{id}:{key}"));
                } else if name == "NotificationClosed" {
                    let (id, reason) = parameters.get::<(u32, u32)>().unwrap();
                    received.borrow_mut().push(format!("closed:{id}:{reason}"));
                }
            },
        );
        fn drain_until(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for notification bus"
                );
                while glib::MainContext::default().iteration(false) {}
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        use glib::variant::ToVariant;
        drain_until(|| {
            connection
                .call_sync(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "NameHasOwner",
                    Some(&("org.freedesktop.Notifications",).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    1000,
                    None::<&gio::Cancellable>,
                )
                .unwrap()
                .get::<(bool,)>()
                .unwrap()
                .0
        });
        let notify_with_timeout =
            |replaces_id: u32, resident: bool, transient: bool, key: &str, timeout: i32| {
                let hints = HashMap::from([
                    ("resident".to_owned(), resident.to_variant()),
                    ("transient".to_owned(), transient.to_variant()),
                ]);
                connection
                    .call_sync(
                        Some("org.freedesktop.Notifications"),
                        "/org/freedesktop/Notifications",
                        "org.freedesktop.Notifications",
                        "Notify",
                        Some(
                            &(
                                "test",
                                replaces_id,
                                "",
                                "summary",
                                "not a shell command",
                                vec![key, "Open"],
                                hints,
                                timeout,
                            )
                                .to_variant(),
                        ),
                        None,
                        gio::DBusCallFlags::NONE,
                        1000,
                        None::<&gio::Cancellable>,
                    )
                    .unwrap()
                    .get::<(u32,)>()
                    .unwrap()
                    .0
            };
        let notify =
            |id, resident, transient, key| notify_with_timeout(id, resident, transient, key, 0);
        let identity = |id| controller.notification_epochs.borrow().live[&id].identity();
        if matches!(
            scenario,
            NotificationRegression::ToastBounds | NotificationRegression::PillBounds
        ) {
            use crate::config::NotificationPosition;
            application.connect_activate(|_| {});
            application.register(None::<&gio::Cancellable>).unwrap();
            let monitor = gdk::Display::default()
                .unwrap()
                .monitors()
                .item(0)
                .and_downcast::<gdk::Monitor>()
                .unwrap();
            let mut config = controller.config.borrow().clone();
            config.notifications.position =
                if matches!(scenario, NotificationRegression::ToastBounds) {
                    NotificationPosition::BelowPill
                } else {
                    NotificationPosition::Pill
                };
            config.notifications.max_visible = 1;
            config.notifications.timeout_ms = 60_000;
            *controller.config.borrow_mut() = config.clone();
            let weak = Rc::downgrade(&controller);
            let expired = Rc::new(move |id, epoch| {
                if let Some(controller) = weak.upgrade() {
                    controller.notification_expired(id, epoch);
                }
            });
            let weak = Rc::downgrade(&controller);
            let dismiss = Rc::new(move |target| {
                if let Some(controller) = weak.upgrade() {
                    controller.dismiss_notification(target);
                }
            });
            let weak = Rc::downgrade(&controller);
            let invoke = Rc::new(move |target, key| {
                if let Some(controller) = weak.upgrade() {
                    controller.invoke_notification_action(target, key);
                }
            });
            let island = IslandWindow::test_notification_window(
                &application,
                &monitor,
                "notification-test",
                &config,
                expired,
                dismiss,
                invoke,
            );
            controller
                .islands
                .borrow_mut()
                .insert("notification-test".into(), island.clone());
            let r1 = notify(0, true, false, "default");
            let r2 = notify(0, true, false, "default");
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&r2)
            });
            let resident_target = identity(r2);
            // The worker accepts the replacement before GTK processes any
            // presentation. Overflow's old-ID expiry must not retire A'.
            let a = notify_with_timeout(0, false, true, "default", 1000);
            let b = notify_with_timeout(0, false, true, "default", 1000);
            let c = notify_with_timeout(0, false, true, "default", 1000);
            assert_eq!(notify_with_timeout(a, false, true, "default", 1000), a);
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .get(&a)
                    .is_some_and(|item| {
                        island
                            .test_notification_deliveries()
                            .iter()
                            .any(|(target, _)| *target == item.identity())
                    })
            });
            assert!(
                signals
                    .borrow()
                    .iter()
                    .all(|signal| signal != &format!("closed:{a}:1")),
                "trim of A must not close A'"
            );
            let mut transient_ids = vec![a, b, c];
            for _ in 0..8 {
                let id = notify_with_timeout(0, false, true, "default", 1000);
                transient_ids.push(id);
                drain_until(|| {
                    controller
                        .notification_epochs
                        .borrow()
                        .live
                        .contains_key(&id)
                });
                let deliveries = island.test_notification_deliveries();
                let limit = if matches!(scenario, NotificationRegression::ToastBounds) {
                    1
                } else {
                    3
                };
                assert!(
                    deliveries.len() <= limit,
                    "actual presentation/backlog exceeds its budget"
                );
                assert!(
                    controller
                        .notification_epochs
                        .borrow()
                        .transient_order
                        .len()
                        <= 2
                );
                assert!(
                    controller
                        .notification_epochs
                        .borrow()
                        .live
                        .values()
                        .filter(|item| item.transient)
                        .count()
                        <= 2
                );
            }
            assert_eq!(
                controller
                    .notifications
                    .borrow()
                    .iter()
                    .map(|item| item.id)
                    .collect::<Vec<_>>(),
                [r2, r1]
            );
            // R2's popup was discarded, not its legitimate resident actions.
            assert!(
                !island
                    .test_notification_deliveries()
                    .iter()
                    .any(|(target, _)| *target == resident_target)
            );
            controller.invoke_notification_action(resident_target, "default".into());
            drain_until(|| signals.borrow().contains(&format!("action:{r2}:default")));
            assert!(
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&r2)
            );
            if matches!(scenario, NotificationRegression::PillBounds) {
                let children = island.test_notification_history_children();
                assert_eq!(children.n_items(), 2);
                let additions = Rc::new(Cell::new(0));
                let observed = additions.clone();
                children.connect_items_changed(move |_, _, _, added| {
                    observed.set(observed.get() + added);
                });
                controller.clear_notification_history(); // release the persistent current pill
                assert_eq!(children.n_items(), 1);
                assert_eq!(additions.get(), 1, "only add the empty-history placeholder");
                assert!(
                    island
                        .test_notification_deliveries()
                        .iter()
                        .all(|(target, _)| target.id != r1 && target.id != r2)
                );
            }
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .transient_order
                    .is_empty()
                    && transient_ids
                        .iter()
                        .all(|id| signals.borrow().contains(&format!("closed:{id}:1")))
            });
            assert!(island.test_notification_deliveries().is_empty());
            for id in &transient_ids {
                assert_eq!(
                    signals
                        .borrow()
                        .iter()
                        .filter(|signal| *signal == &format!("closed:{id}:1"))
                        .count(),
                    1,
                    "each real worker delivery must retire once, never its replacement prematurely"
                );
                assert!(
                    !controller
                        .notification_epochs
                        .borrow()
                        .live
                        .contains_key(id)
                );
            }
            if matches!(scenario, NotificationRegression::ToastBounds) {
                controller.clear_notification_history();
            }
            drain_until(|| {
                signals.borrow().contains(&format!("closed:{r1}:2"))
                    && signals.borrow().contains(&format!("closed:{r2}:2"))
            });
            assert!(controller.notification_epochs.borrow().live.is_empty());
            assert_eq!(signals.borrow().len(), transient_ids.len() + 3);
            assert!(
                signals
                    .borrow()
                    .iter()
                    .position(|signal| signal == &format!("action:{r2}:default"))
                    .unwrap()
                    < signals
                        .borrow()
                        .iter()
                        .position(|signal| signal == &format!("closed:{r2}:2"))
                        .unwrap()
            );
            // Replacements and discards must cancel actual GLib sources, not
            // merely invalidate generation counters and accumulate dead timers.
            let timed = notify_with_timeout(0, false, true, "default", 1000);
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&timed)
            });
            let old_target = identity(timed);
            let old_sources = island.test_notification_timeout_sources();
            assert_eq!(old_sources.len(), 1);
            assert_eq!(
                notify_with_timeout(timed, false, true, "default", 1000),
                timed
            );
            drain_until(|| identity(timed).revision != old_target.revision);
            assert!(old_sources.iter().all(glib::Source::is_destroyed));
            assert!(
                !signals.borrow().contains(&format!("closed:{timed}:1")),
                "replacement removal is not expiry"
            );
            let replaced_sources = island.test_notification_timeout_sources();
            let next = notify_with_timeout(0, false, true, "default", 1000);
            let last = notify_with_timeout(0, false, true, "default", 1000);
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&last)
            });
            assert!(
                replaced_sources.iter().all(glib::Source::is_destroyed),
                "discarded delivery's timeout must be cancelled"
            );
            drain_until(|| {
                controller.notification_epochs.borrow().live.is_empty()
                    && [timed, next, last]
                        .iter()
                        .all(|id| signals.borrow().contains(&format!("closed:{id}:1")))
            });
            assert!(island.test_notification_timeout_sources().is_empty());
            island.destroy();
            return;
        }
        if matches!(scenario, NotificationRegression::UnpresentedBounds) {
            // Even never-expiring/inhibited/no-output transients need a
            // lifetime budget independent of archive capacity and UI timers.
            let mut ids = Vec::new();
            for _ in 0..8 {
                let id = notify(0, true, true, "default");
                ids.push(id);
                drain_until(|| {
                    controller
                        .notification_epochs
                        .borrow()
                        .live
                        .contains_key(&id)
                });
                assert!(controller.notification_epochs.borrow().live.len() <= 2);
                assert!(controller.notifications.borrow().is_empty());
            }
            drain_until(|| signals.borrow().len() == 6);
            for id in &ids[..6] {
                assert!(signals.borrow().contains(&format!("closed:{id}:1")));
            }
            let remaining: Vec<_> = controller
                .notification_epochs
                .borrow()
                .live
                .values()
                .map(Notification::identity)
                .collect();
            for target in remaining {
                controller.dismiss_notification(target);
            }
            drain_until(|| signals.borrow().len() == 8);
            assert!(controller.notification_epochs.borrow().live.is_empty());
            for inhibited in [false, true] {
                if inhibited {
                    controller.set_notification_inhibition(NotificationInhibition::Indefinite);
                }
                let mut sources = Vec::new();
                let before = signals.borrow().len();
                for _ in 0..8 {
                    let id = notify_with_timeout(0, true, true, "default", 60_000);
                    drain_until(|| {
                        controller
                            .notification_epochs
                            .borrow()
                            .live
                            .contains_key(&id)
                    });
                    let registry = controller.notification_epochs.borrow();
                    assert!(registry.live.len() <= 2);
                    assert!(registry.unpresented_timeouts.len() <= 2);
                    sources.extend(registry.unpresented_timeouts.values().filter_map(|source| {
                        glib::MainContext::default().find_source_by_id(source)
                    }));
                }
                let remaining: Vec<_> = controller
                    .notification_epochs
                    .borrow()
                    .live
                    .values()
                    .map(Notification::identity)
                    .collect();
                for target in remaining {
                    controller.dismiss_notification(target);
                }
                drain_until(|| signals.borrow().len() == before + 8);
                assert!(
                    controller
                        .notification_epochs
                        .borrow()
                        .unpresented_timeouts
                        .is_empty()
                );
                assert!(
                    sources.iter().all(glib::Source::is_destroyed),
                    "discarded unpresented timers must not accumulate"
                );
            }
            return;
        }
        if matches!(scenario, NotificationRegression::Replacements) {
            // All four Notify calls complete on the worker before GTK drains
            // any Show event. C will evict A's old revision, not A'.
            let a = notify(0, false, false, "default");
            let b = notify(0, false, false, "default");
            let c = notify(0, false, false, "default");
            assert_eq!(notify(a, false, false, "default"), a);
            drain_until(|| {
                controller
                    .notifications
                    .borrow()
                    .first()
                    .is_some_and(|item| item.id == a)
                    && controller
                        .notification_epochs
                        .borrow()
                        .live
                        .contains_key(&c)
                    && signals.borrow().len() == 1
            });
            assert_eq!(&*signals.borrow(), &[format!("closed:{b}:2")]);
            assert_eq!(
                controller
                    .notifications
                    .borrow()
                    .iter()
                    .map(|item| item.id)
                    .collect::<Vec<_>>(),
                [a, c]
            );
            let old = identity(a);
            let epoch = controller.notification_epochs.borrow().active[&a];
            // Same key offered by the replacement: validating just the key
            // is insufficient. Invoke while GTK still knows only the old A'.
            assert_eq!(notify(a, false, false, "default"), a);
            controller.invoke_notification_action(old, "default".into());
            controller
                .notification_command_sender
                .try_send(NotificationCommand::Close {
                    target: old,
                    reason: CloseReason::Dismissed,
                })
                .unwrap();
            drain_until(|| identity(a).revision != old.revision);
            let current = identity(a);
            assert!(
                !controller.forget_notification(old),
                "late worker Closed must not forget a replacement"
            );
            controller.dismiss_notification(old); // stale dismiss button
            controller.invoke_notification_action(old, "default".into()); // stale action button
            controller.notification_expired(a, epoch); // stale popup timer
            assert_eq!(identity(a), current);
            controller.invoke_notification_action(current, "default".into());
            drain_until(|| {
                signals.borrow().len() >= 3
                    && !controller
                        .notification_epochs
                        .borrow()
                        .live
                        .contains_key(&a)
            });
            assert_eq!(
                &*signals.borrow(),
                &[
                    format!("closed:{b}:2"),
                    format!("action:{a}:default"),
                    format!("closed:{a}:2")
                ]
            );
            assert_eq!(
                controller.notifications.borrow().len(),
                1,
                "atomic worker closure must reconcile GTK history"
            );
            let old_c = identity(c);
            assert_eq!(notify(c, false, false, "default"), c);
            controller.clear_notification_history(); // queues old Close(C)
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .get(&c)
                    .is_some_and(|item| item.revision != old_c.revision)
            });
            let new_c = identity(c);
            controller.invoke_notification_action(new_c, "default".into());
            drain_until(|| {
                signals.borrow().len() >= 5 && controller.notifications.borrow().is_empty()
            });
            assert_eq!(
                &signals.borrow()[3..],
                &[format!("action:{c}:default"), format!("closed:{c}:2")]
            );
            return;
        }
        if matches!(scenario, NotificationRegression::Reload) {
            let first = notify(0, true, false, "default");
            let second = notify(0, true, false, "default");
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&second)
            });
            let first_target = identity(first);
            let second_target = identity(second);
            let transient = notify(0, false, true, "default");
            drain_until(|| {
                controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&transient)
            });
            let transient_epoch = controller.notification_epochs.borrow().active[&transient];
            assert_eq!(
                controller
                    .notifications
                    .borrow()
                    .iter()
                    .map(|item| item.id)
                    .collect::<Vec<_>>(),
                [second, first]
            );
            assert!(
                signals.borrow().is_empty(),
                "transients must not evict retained history"
            );
            let mut config = controller.config.borrow().clone();
            config.notifications.max_history = 1;
            std::fs::write(&controller.config_path, toml::to_string(&config).unwrap()).unwrap();
            controller
                .reload_config()
                .expect("exercise the actual config reload path");
            assert_eq!(
                controller
                    .notifications
                    .borrow()
                    .iter()
                    .map(Notification::identity)
                    .collect::<Vec<_>>(),
                [second_target]
            );
            assert_eq!(controller.notification_epochs.borrow().live.len(), 1);
            assert!(
                !controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&transient)
            );
            assert!(
                !controller
                    .notification_epochs
                    .borrow()
                    .live
                    .contains_key(&first)
            );
            drain_until(|| signals.borrow().len() == 2);
            assert_eq!(
                &*signals.borrow(),
                &[format!("closed:{transient}:2"), format!("closed:{first}:2")]
            );
            controller.notification_expired(transient, transient_epoch);
            controller.invoke_notification_action(first_target, "default".into());
            controller.invoke_notification_action(second_target, "default".into());
            drain_until(|| signals.borrow().len() == 3);
            assert_eq!(signals.borrow()[2], format!("action:{second}:default"));
            assert_eq!(
                identity(second),
                second_target,
                "retained resident history survives reload"
            );
            controller.clear_notification_history();
            drain_until(|| signals.borrow().len() == 4);
            assert_eq!(signals.borrow()[3], format!("closed:{second}:2"));
            return;
        }
        let id = notify(0, false, false, "default");
        drain_until(|| {
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&id)
        });
        let epoch = controller.notification_epochs.borrow().active[&id];
        let original = identity(id);
        controller.notification_expired(id, epoch);
        controller
            .notification_epochs
            .borrow_mut()
            .clear_presentations();
        assert!(
            signals.borrow().is_empty(),
            "popup timeout must not retire client action handlers"
        );
        assert_eq!(controller.notifications.borrow().len(), 1);
        controller.invoke_notification_action(original, "not-offered".into());
        assert!(
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&id)
        );
        use crate::ui::{NotificationCircle, NotificationCircleCallbacks};
        let weak = Rc::downgrade(&controller);
        let circle = NotificationCircle::new(
            &crate::config::NotificationConfig::default(),
            crate::config::IconStyle::default(),
            1.0,
            NotificationCircleCallbacks {
                invoke: Rc::new(move |id, key| {
                    if let Some(controller) = weak.upgrade() {
                        controller.invoke_notification_action(id, key);
                    }
                }),
                dismiss: Rc::new(|_| {}),
                clear: Rc::new(|| {}),
                inhibit: Rc::new(|_| {}),
                open_full: Rc::new(|| {}),
            },
        )
        .unwrap();
        fn action_button(root: &gtk::Widget) -> gtk::Button {
            let mut pending = vec![root.clone()];
            while let Some(widget) = pending.pop() {
                if let Some(button) = widget.downcast_ref::<gtk::Button>()
                    && button.label().as_deref() == Some("Open")
                {
                    return button.clone();
                }
                let mut child = widget.first_child();
                while let Some(widget) = child {
                    child = widget.next_sibling();
                    pending.push(widget);
                }
            }
            panic!("offered action must have an accessible history button");
        }
        circle.update(&controller.notifications.borrow());
        action_button(circle.host.widget()).emit_clicked();
        drain_until(|| signals.borrow().len() == 2);
        assert_eq!(
            &*signals.borrow(),
            &[format!("action:{id}:default"), format!("closed:{id}:2")]
        );
        controller.invoke_notification_action(original, "default".into());
        assert!(controller.notifications.borrow().is_empty());

        let resident = notify(0, true, false, "reply");
        drain_until(|| {
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&resident)
        });
        let epoch = controller.notification_epochs.borrow().active[&resident];
        controller.notification_expired(resident, epoch);
        circle.update(&controller.notifications.borrow());
        let old_reply = action_button(circle.host.widget());
        old_reply.emit_clicked();
        old_reply.emit_clicked();
        drain_until(|| signals.borrow().len() == 4);
        assert_eq!(
            &signals.borrow()[2..],
            &[
                format!("action:{resident}:reply"),
                format!("action:{resident}:reply")
            ]
        );
        assert!(
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&resident)
        );
        // Even a replacement offering the same key invalidates old buttons
        // and timers: the old GTK button must carry its delivery revision.
        let old_resident = identity(resident);
        assert_eq!(notify(resident, true, false, "reply"), resident);
        drain_until(|| identity(resident).revision != old_resident.revision);
        controller.notification_expired(resident, epoch);
        assert!(
            controller
                .notification_epochs
                .borrow()
                .active
                .contains_key(&resident)
        );
        old_reply.emit_clicked();
        circle.update(&controller.notifications.borrow());
        action_button(circle.host.widget()).emit_clicked();
        drain_until(|| signals.borrow().len() == 5);
        controller.clear_notification_history();
        drain_until(|| signals.borrow().len() == 6);
        assert_eq!(signals.borrow()[5], format!("closed:{resident}:2"));

        let transient = notify(0, false, true, "default");
        drain_until(|| {
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&transient)
        });
        let epoch = controller.notification_epochs.borrow().active[&transient];
        let transient_target = identity(transient);
        controller.notification_expired(transient, epoch);
        drain_until(|| signals.borrow().len() == 7);
        assert_eq!(signals.borrow()[6], format!("closed:{transient}:1"));
        assert!(controller.notifications.borrow().is_empty());
        controller.invoke_notification_action(transient_target, "default".into());

        let closed = notify(0, false, false, "default");
        drain_until(|| {
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&closed)
        });
        let closed_target = identity(closed);
        connection
            .call_sync(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "CloseNotification",
                Some(&(closed,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                1000,
                None::<&gio::Cancellable>,
            )
            .unwrap();
        drain_until(|| {
            !controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&closed)
        });
        controller.invoke_notification_action(closed_target, "default".into());
        drain_until(|| signals.borrow().len() == 8);
        assert_eq!(signals.borrow()[7], format!("closed:{closed}:3"));
        // The worker independently rejects dead IDs and invented keys.
        controller
            .notification_command_sender
            .try_send(NotificationCommand::InvokeAction {
                target: closed_target,
                action_key: "default".into(),
            })
            .unwrap();
        let first = notify(0, false, false, "default");
        let second = notify(0, false, false, "default");
        let third = notify(0, false, false, "default");
        drain_until(|| {
            controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&third)
        });
        assert!(
            !controller
                .notification_epochs
                .borrow()
                .live
                .contains_key(&first)
        );
        assert_eq!(
            controller
                .notifications
                .borrow()
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [third, second]
        );
        drain_until(|| signals.borrow().len() == 9);
        assert_eq!(signals.borrow()[8], format!("closed:{first}:2"));
        controller
            .notification_command_sender
            .try_send(NotificationCommand::InvokeAction {
                target: identity(third),
                action_key: "invented".into(),
            })
            .unwrap();
        controller.clear_notification_history();
        drain_until(|| signals.borrow().len() == 11);
        assert_eq!(
            &signals.borrow()[9..],
            &[format!("closed:{third}:2"), format!("closed:{second}:2")]
        );
    }

    #[test]
    fn notification_inhibition_toggle_enables_and_cancels_any_mode() {
        let deadline = UNIX_EPOCH + Duration::from_secs(60);
        let timed = NotificationInhibition::Until(deadline);
        assert_eq!(
            NotificationInhibition::Off.toggled(),
            NotificationInhibition::Indefinite
        );
        assert_eq!(
            NotificationInhibition::Indefinite.toggled(),
            NotificationInhibition::Off
        );
        assert_eq!(timed.at(UNIX_EPOCH).toggled(), NotificationInhibition::Off);
        assert_eq!(timed.remaining(UNIX_EPOCH), Some(Duration::from_secs(60)));
        assert_eq!(
            timed.at(deadline).toggled(),
            NotificationInhibition::Indefinite
        );
    }

    #[test]
    fn formats_exact_inhibit_duration_units() {
        assert_eq!(format_inhibit_duration(3_600_000), "1h");
        assert_eq!(format_inhibit_duration(6_000_000), "100m");
        assert_eq!(format_inhibit_duration(1_500), "1500ms");
    }
}
