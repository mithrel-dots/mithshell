//! Native GPUI frontend: the only shell. It speaks the IPC wire protocol and
//! runs the service workers.
mod circles;
mod desktop;
mod desktop_widgets;
mod icons;
mod island;
mod launcher;
mod layers;
mod lock;
mod memory;
mod notices;
mod outputs;
mod routing;
mod services;
pub mod styles;
mod tray_runtime;
mod tray_ui;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use anyhow::{Context as _, Result, bail};
use async_channel::Sender;
use gpui::{App, AppContext, BorrowAppContext, DisplayId, Entity, Global, QuitMode};
use serde_json::json;

use crate::{
    cli::{Cli, Command, SetupCommand},
    command_client,
    config::{self, AppConfig, ThemeConfig},
    ipc::{self, IpcCommand, MonitorTarget, OsdKind, Response},
    media::VisualizerLevels,
    setup,
    state::{
        BatteryState, HyprlandSnapshot, MediaState, Notification, OsdState, Palette, PhoneState,
        SystemSnapshot, TrayItem, Urgency, WeatherState,
    },
    system::{self, AudioMutation},
    tarragon::{self, TarragonCommand},
    theme, tray, weather,
};
use island::{Island, Page};
use launcher::Launcher;
use notices::Notices;
use outputs::Outputs;

struct ShellState {
    locked: Rc<Cell<bool>>,
    hyprland: HyprlandSnapshot,
    system: SystemSnapshot,
    media: Option<MediaState>,
    media_observed_at: std::time::Instant,
    visualizer: VisualizerLevels,
    weather: Option<WeatherState>,
    /// The latest fetch failed; only shown while nothing is cached.
    weather_failed: bool,
    palette: Palette,
    phones: Vec<PhoneState>,
    steam_controllers: Vec<BatteryState>,
    tray: Vec<TrayItem>,
    notifications: Vec<Notification>,
    audio_mutation: Sender<(tarragon::ActionPermit, AudioMutation)>,
    pending_volume: system::PendingVolume,
    tarragon_connected: bool,
}

struct Shell {
    model: Entity<ShellState>,
    notification_focus: std::sync::Weak<()>,
    config_path: PathBuf,
    config: AppConfig,
    theme_config: ThemeConfig,
    theme_generation: theme::Generation,
    theme_pending: bool,
    theme_commit_pending: bool,
    gtk_refresh_deferred: bool,
    theme_error: Option<String>,
    weather_generation: theme::Generation,
    weather_poller: weather::Poller,
    system_cache: system::SystemState,
    displays: HashMap<String, DisplayId>,
    overview_columns: HashMap<String, (DisplayId, layers::LayerHandle<Island>)>,
    islands: HashMap<String, (DisplayId, layers::LayerHandle<Island>)>,
    launchers: HashMap<String, Launcher>,
    desktop: desktop::Hosts,
    tarragon: Option<Sender<TarragonCommand>>,
    tarragon_plugins: usize,
    tarragon_results: Option<(u64, usize)>,
    notices: Notices,
    tray_runtime: tray_runtime::TrayRuntime,
    _voice: Option<Entity<crate::voice::Voice>>,
    locker: Option<Entity<lock::Locker>>,
    no_animations: bool,
}

impl Global for Shell {}

#[derive(Default)]
struct LauncherActions(Arc<tarragon::ActionGate>);
impl Global for LauncherActions {}

fn actions_blocked(cx: &App) -> bool {
    cx.try_global::<Shell>()
        .is_some_and(|shell| shell.blocks_actions(cx))
}

fn action_permit(cx: &App) -> Option<tarragon::ActionPermit> {
    let permit = cx.global::<LauncherActions>().0.permit();
    (!actions_blocked(cx) && permit.is_current()).then_some(permit)
}

fn notification_command(cx: &App, command: crate::notifications::NotificationCommand) {
    if let Some(permit) = action_permit(cx) {
        cx.global::<Shell>()
            .notices
            .command(crate::notifications::NotificationCommand::Scoped(
                permit,
                Box::new(command),
            ));
    }
}

fn request_from_island(command: IpcCommand, cx: &mut App) {
    let Some(permit) = action_permit(cx) else {
        return;
    };
    // Window input runs while its island is borrowed; route after the event.
    cx.defer(move |cx| {
        if !permit.is_current() {
            return;
        }
        if let Err(error) = cx.update_global::<Shell, _>(|shell, cx| shell.command(command, cx)) {
            log::warn!("island action: {error:#}");
        }
    });
}

fn workspace_feedback(
    monitor: String,
    workspace: i64,
    permit: tarragon::ActionPermit,
    cx: &mut App,
) {
    // The click is dispatched inside the same island we may need to update.
    cx.defer(move |cx| {
        if !permit.is_current() {
            return;
        }
        cx.update_global::<Shell, _>(|shell, cx| {
            let state = OsdState {
                kind: OsdKind::Workspace,
                value: workspace.clamp(0, 100) as u8,
                muted: false,
                timeout_ms: 900,
            };
            if let Err(error) = shell.osd(&MonitorTarget::Named(monitor), state, true, cx) {
                log::warn!("workspace OSD: {error:#}");
            }
        })
    });
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Overview {
            monitor,
            show,
            windows,
            live,
            shm,
            animations,
        } => crate::overview::run(cli.socket, monitor, show, windows, live, shm, animations),
        Command::Completions { shell } => {
            command_client::generate_completions(shell);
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
        } => {
            memory::configure_allocator();
            crate::latency::init();
            let config_path = config::config_path(config)?;
            let config = AppConfig::load(&config_path)?;
            outputs::verify_inherited_socket()?;
            let app = gpui_platform::linux(gpui::WindowingModes::WAYLAND);
            let socket = ipc::socket_path(cli.socket)?;
            let result = Rc::new(RefCell::new(Ok(None)));
            let startup = result.clone();
            let run = app.with_quit_mode(QuitMode::Explicit).try_run(move |cx| {
                let started = Shell::start(
                    cx,
                    socket,
                    config_path,
                    config,
                    test_battery,
                    no_global_services,
                    no_animations,
                );
                if started.is_err() {
                    // Linux calloop clears its stop flag when it enters run after this callback.
                    cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
                }
                *startup.borrow_mut() = started;
                cx.on_app_quit(move |_| {
                    if let Ok(Some(listener)) = &*startup.borrow() {
                        listener.begin_shutdown();
                    }
                    std::future::ready(())
                })
                .detach();
            });
            // Join here: native GPUI gives quit observers only 200 ms.
            if let Some(listener) = result.replace(Ok(None))? {
                listener.shutdown();
            }
            run
        }
        command => command_client::run(ipc::socket_path(cli.socket)?, command),
    }
}

impl Shell {
    fn start(
        cx: &mut App,
        socket: PathBuf,
        config_path: PathBuf,
        mut config: AppConfig,
        test_battery: Option<u8>,
        no_globals: bool,
        no_animations: bool,
    ) -> Result<Option<tarragon::Listener>> {
        cx.default_global::<LauncherActions>();
        let layer_shell_version = cx.layer_shell_version().context(
            "Wayland compositor does not support zwlr_layer_shell_v1; cannot create GPUI islands",
        )?;
        let listener = ipc::bind_runtime_socket(&socket)?;
        if no_animations {
            config.shell.animation_ms = 0;
            config.shell.motion = None;
        }
        let (requests, incoming) = async_channel::bounded(ipc::MAX_CLIENTS);
        ipc::start_server(listener, requests)?;
        let system_cache = system::SystemState::new(test_battery);
        let (audio_mutation, audio_rx) = async_channel::unbounded();
        system::start_scoped_audio_mutation_worker(audio_rx);
        let mut theme_config = config.theme.clone();
        if let Some(saved) = theme::load_override()? {
            theme::apply_override(&mut theme_config, saved);
        }
        let fallback = theme::generate(&ThemeConfig::default())?;
        let mut tray_cache = Vec::new();
        let mut tray_runtime = tray_runtime::TrayRuntime::new(!no_globals, tray::start_listener);
        let tray_updates = tray_runtime.configure(config.tray.enabled, &mut tray_cache);
        styles::install(cx, &config_path, &fallback, config.icons.style);
        let model = cx.new(|_| ShellState {
            locked: Rc::default(),
            hyprland: Default::default(),
            system: system_cache.snapshot().clone(),
            media: None,
            media_observed_at: std::time::Instant::now(),
            visualizer: Default::default(),
            weather: None,
            weather_failed: false,
            palette: fallback,
            phones: vec![],
            steam_controllers: vec![],
            notifications: vec![],
            tray: tray_cache,
            audio_mutation,
            pending_volume: Default::default(),
            tarragon_connected: false,
        });
        let weather_generation = theme::Generation::default();
        let (tx, weather_rx) = async_channel::unbounded();
        let weather_poller = weather::start_poller(
            weather_generation.next(),
            config.weather.provider,
            config.weather.city.clone(),
            tx,
        );
        let (tx, search_rx) = async_channel::unbounded();
        let tarragon = (!no_globals).then(|| tarragon::Listener::start(tx));
        let (tx, notice_rx) = async_channel::unbounded();
        // `enabled` controls presentation, not the lifetime of the D-Bus name.
        let notices = Notices::new(if no_globals {
            async_channel::unbounded().0
        } else {
            crate::notifications::start_server(tx).0
        });

        let voice =
            crate::voice::Voice::start(cx, &config, no_globals, !no_animations, &model, |s| {
                &s.palette
            });
        let locker = (!no_globals && cx.supports_session_lock()).then(|| {
            let palette = model.read(cx).palette.clone();
            let locker = lock::Locker::start(&config, &palette, cx);
            cx.observe(&locker, |locker, cx| {
                let blocked = locker.read(cx).blocks_actions();
                cx.update_global::<Shell, _>(|shell, cx| shell.set_lock_blocked(blocked, cx));
            })
            .detach();
            locker
        });
        cx.set_global(Self {
            model,
            notification_focus: Default::default(),
            config_path,
            config,
            theme_config: theme_config.clone(),
            theme_generation: Default::default(),
            theme_pending: false,
            theme_commit_pending: false,
            gtk_refresh_deferred: false,
            theme_error: None,
            weather_generation,
            weather_poller,
            system_cache,
            displays: HashMap::new(),
            islands: HashMap::new(),
            overview_columns: HashMap::new(),
            launchers: HashMap::new(),
            desktop: Default::default(),
            tarragon: tarragon.as_ref().map(|worker| worker.sender.clone()),
            tarragon_plugins: 0,
            tarragon_results: None,
            notices,
            tray_runtime,
            _voice: voice,
            locker,
            no_animations,
        });
        services::attach(cx, no_globals, incoming, weather_rx, search_rx, notice_rx);
        if let Some((generation, receiver)) = tray_updates {
            services::attach_tray(cx, generation, receiver);
        }
        cx.update_global::<Shell, _>(|shell, cx| {
            shell.set_lock_blocked(shell.blocks_actions(cx), cx);
            shell.update_lock_presentation(cx);
        });
        Outputs::observe(cx, layer_shell_version);
        // Escape, compositor close and detaching a launcher can remove its host
        // without an IPC command. Read the surviving sessions after the window update.
        cx.on_window_closed(|cx, _| Self::host_changed(cx)).detach();
        cx.update_global::<Shell, _>(|shell, cx| shell.queue_palette(cx));
        Ok(tarragon)
    }

    fn blocks_actions(&self, cx: &App) -> bool {
        self.locker
            .as_ref()
            .is_some_and(|locker| locker.read(cx).blocks_actions())
    }

    fn set_lock_blocked(&mut self, blocked: bool, cx: &mut App) {
        if self.model.read(cx).locked.get() == blocked {
            return;
        }
        self.model.update(cx, |state, cx| {
            state.locked.set(blocked);
            if blocked {
                state.pending_volume.clear();
            }
            cx.notify();
        });
        if blocked {
            self.close_columns(cx);
            if self.theme_commit_pending {
                self.queue_palette(cx);
            }
            for launcher in self.launchers.drain().map(|(_, launcher)| launcher) {
                launcher.close(cx);
            }
        }
        for (_, handle) in self.islands.values() {
            let _ = handle
                .get()
                .update(cx, |island, window, cx| island.lock_changed(window, cx));
        }
        if let Some(voice) = &self._voice {
            voice.update(cx, |voice, cx| voice.set_locked(blocked, cx));
        }
        self.sync_notices(cx);
    }

    fn update_lock_presentation(&self, cx: &mut App) {
        if let Some(locker) = &self.locker {
            let state = self.model.read(cx);
            let presentation = lock::Presentation::new(
                &self.config,
                &state.palette,
                &state.system,
                state.weather.as_ref(),
            );
            locker.update(cx, |locker, cx| locker.set_presentation(presentation, cx));
        }
    }

    fn close_columns(&mut self, cx: &mut App) {
        for (_, (_, handle)) in self.overview_columns.drain() {
            let _ = handle.get().update(cx, |_, w, _| w.remove_window());
        }
    }

    fn reconcile(&mut self, cx: &mut App) {
        let mut available = outputs::connected(cx);
        let displays: HashMap<_, _> = available
            .iter()
            .map(|(name, (id, _))| (name.clone(), *id))
            .collect();
        self.launchers.retain(|name, launcher| {
            if displays
                .get(name)
                .is_some_and(|id| self.displays.get(name) == Some(id))
            {
                return true;
            }
            launcher.close(cx);
            false
        });
        self.overview_columns.retain(|name, (id, handle)| {
            if displays.get(name) == Some(id) {
                return true;
            }
            let _ = handle.get().update(cx, |_, w, _| w.remove_window());
            false
        });
        self.displays = displays;
        available.retain(|name, _| self.config.shell.shows_on(name));
        self.islands.retain(|name, (id, handle)| {
            if let Some(&(display_id, size)) = available.get(name)
                && display_id == *id
            {
                let _ = handle.get().update(cx, |island, window, cx| {
                    island.resize_for_output(size, window, cx);
                });
                return true;
            }
            let _ = handle
                .get()
                .update(cx, |_, window, _| window.remove_window());
            false
        });
        self.desktop
            .reconcile(&self.config, &self.config_path, &available, &self.model, cx);
        for (name, (id, _)) in available {
            if self.islands.contains_key(&name) {
                continue;
            }
            match island::open(cx, id, name.clone(), &self.config, self.model.clone()) {
                Ok(window) => {
                    self.islands.insert(name, (id, window));
                }
                Err(error) => log::error!("cannot open GPUI island on {name}: {error:#}"),
            }
        }
        self.sync_notices(cx);
    }

    fn sync_notices(&mut self, cx: &mut App) {
        self.launchers.retain(|_, launcher| launcher.is_alive(cx));
        let outputs: Vec<_> = self
            .islands
            .iter()
            .filter(|_| !self.model.read(cx).locked.get())
            .map(|(name, (id, _))| (name.clone(), *id, self.launchers.contains_key(name)))
            .collect();
        self.notices.sync(&self.config, &outputs, &self.model, cx);
    }

    fn host_changed(cx: &App) {
        // Both a remounted editor and a hot-unplugged window can still be
        // borrowed in their close callback. Reconcile on the next executor turn.
        cx.spawn(async |cx| cx.update_global::<Shell, _>(Shell::sync_notices))
            .detach();
    }

    fn targets(
        &self,
        target: &MonitorTarget,
        routing: Option<Urgency>,
        cx: &App,
    ) -> Result<Vec<String>> {
        routing::target_names(
            &self.model.read(cx).hyprland,
            &self.islands,
            target,
            routing.map(|urgency| (&self.config.notifications, urgency)),
        )
    }

    fn search(&mut self, target: &MonitorTarget, cx: &mut App) -> Result<()> {
        if !self.model.read(cx).tarragon_connected {
            bail!("TarraGon is not connected");
        }
        let sender = self.tarragon.as_ref().context("TarraGon is disabled")?;
        for name in
            routing::target_names(&self.model.read(cx).hyprland, &self.displays, target, None)?
        {
            let display = self.displays[&name];
            let island = self.islands.get(&name).map(|(_, handle)| handle);
            if let Some(launcher) = self.launchers.get(&name)
                && launcher.present(cx)
            {
                continue;
            }
            let launcher = match (self.config.launcher.presentation, island) {
                (config::LauncherPresentation::Integrated, Some(island)) => {
                    island.get().update(cx, |island, w, cx| {
                        let host = cx.weak_entity();
                        let (launcher, view) = Launcher::mount(
                            w,
                            cx,
                            sender.clone(),
                            &self.config.shell,
                            {
                                let host = host.clone();
                                move |w, cx| {
                                    let _ = host
                                        .update(cx, |island, cx| island.set_launcher(None, w, cx));
                                    Self::host_changed(cx);
                                }
                            },
                            move |wide, w, cx| {
                                let _ = host
                                    .update(cx, |island, cx| island.set_launcher_wide(wide, w, cx));
                            },
                        );
                        island.set_launcher(Some(view), w, cx);
                        launcher
                    })?
                }
                _ => {
                    let launcher =
                        Launcher::open(cx, display, island, sender.clone(), &self.config)?;
                    if let Some(island) = island {
                        island
                            .get()
                            .update(cx, |view, w, cx| view.show(Page::Compact, w, cx))?;
                    }
                    launcher
                }
            };
            self.launchers.insert(name, launcher);
        }
        self.sync_notices(cx);
        Ok(())
    }

    fn osd(
        &self,
        target: &MonitorTarget,
        state: OsdState,
        route_from_source: bool,
        cx: &mut App,
    ) -> Result<()> {
        anyhow::ensure!(!self.blocks_actions(cx), "session lock is active");
        let policy =
            (route_from_source && self.config.osd.follow_notifications).then_some(Urgency::Normal);
        for name in self.targets(target, policy, cx)? {
            let launcher_open = self.launchers.get(&name).is_some_and(|l| l.is_open(cx));
            self.islands[&name].1.get().update(cx, |view, w, cx| {
                view.show(
                    Page::Osd {
                        state: state.clone(),
                        launcher_open,
                    },
                    w,
                    cx,
                )
            })?;
        }
        Ok(())
    }

    fn command(&mut self, command: IpcCommand, cx: &mut App) -> Result<Response> {
        use IpcCommand::*;
        anyhow::ensure!(
            !self.blocks_actions(cx)
                || matches!(
                    command,
                    Status | ThemeCurrent | Latency { reset: false } | Unlock
                ),
            "session lock is active"
        );
        let message = match command {
            Status => {
                let windows: serde_json::Map<_, _> = self
                    .islands
                    .iter()
                    .filter_map(|(name, (_, handle))| {
                        let launcher = self.launchers.get(name);
                        let search_open = launcher.is_some_and(|l| l.is_open(cx));
                        let detached = search_open && launcher.is_some_and(|l| l.is_detached(cx));
                        let mut window = handle
                            .get()
                            .update(cx, |island, w, cx| island.debug_state(w, cx))
                            .ok()?;
                        window["search_visible"] = json!(
                            search_open
                                && !detached
                                && self.config.launcher.presentation
                                    == config::LauncherPresentation::Independent
                        );
                        window["search_open"] = json!(search_open);
                        window["launcher_detached"] = json!(detached);
                        let (queued, toasts) = self.notices.output_counts(name, cx);
                        window["notification_queued"] = queued.into();
                        window["notification_toasts"] = toasts.into();
                        Some((name.clone(), window))
                    })
                    .collect();
                let state = self.model.read(cx);
                let mut status = json!({
                    "backend":"gpui", "config":self.config_path, "windows":windows,
                    "hyprland":state.hyprland, "system":state.system, "media":state.media,
                    "weather":state.weather, "phones":state.phones, "steam_controllers":state.steam_controllers,
                    "notifications":state.notifications,
                     "notification_inhibition": self.notices.status(),
                    "palette":state.palette, "theme":{"pending":self.theme_pending, "error":self.theme_error},
                     "tarragon":{"connected":state.tarragon_connected, "plugins":self.tarragon_plugins,
                                "results":self.tarragon_results.map_or(0, |(_, count)| count)},
                    "lock_supported":false, "lock_blocked":false, "lock":null,
                    "logind":{"session":null,"error":null,"authority_error":null,
                              "inhibitor_error":null,"preparing_for_sleep":false}
                });
                if let Some(locker) = &self.locker {
                    status
                        .as_object_mut()
                        .unwrap()
                        .extend(locker.read(cx).status(cx));
                }
                return Ok(Response::with_data("daemon is running", status));
            }
            Toggle { ref monitor }
            | Close { ref monitor }
            | Open { ref monitor }
            | Weather { ref monitor } => {
                let names = if matches!(command, Close { .. } | Toggle { .. }) {
                    let hosts: HashMap<_, _> = self
                        .islands
                        .keys()
                        .chain(self.launchers.keys())
                        .map(|name| (name.clone(), ()))
                        .collect();
                    routing::target_names(&self.model.read(cx).hyprland, &hosts, monitor, None)?
                } else {
                    self.targets(monitor, None, cx)?
                };
                for name in names {
                    // A closing launcher stays registered so a reopen revives it.
                    let launcher = self.launchers.get(&name);
                    let search_open = launcher.is_some_and(|l| l.is_open(cx));
                    if let Some(launcher) = launcher {
                        launcher.dismiss(cx);
                    }
                    let Some((_, island)) = self.islands.get(&name) else {
                        continue;
                    };
                    island.get().update(cx, |island, w, cx| match command {
                        Toggle { .. } if !search_open => island.toggle(w, cx),
                        Weather { .. } => island.show(Page::Weather, w, cx),
                        Open { .. } => island.show(Page::Dashboard, w, cx),
                        _ => island.show(Page::Compact, w, cx),
                    })?;
                }
                self.sync_notices(cx);
                match command {
                    Toggle { .. } => "dashboard toggled",
                    Weather { .. } => "weather forecast opened",
                    Open { .. } => "dashboard opened",
                    _ => "island collapsed",
                }
            }
            Search { monitor } => {
                self.search(&monitor, cx)?;
                "TarraGon search opened"
            }
            Osd {
                monitor,
                kind,
                value,
                timeout_ms,
            } => {
                let state = self.model.read(cx);
                let feedback =
                    routing::osd_feedback(kind, value, timeout_ms, &state.system, &state.hyprland);
                self.osd(&monitor, feedback, monitor == MonitorTarget::Focused, cx)?;
                return Ok(Response::ok(format!("{kind:?} OSD shown")));
            }
            ToggleWidgets => self.desktop.toggle(&self.config.shell, cx),
            Inhibit { duration_ms } => {
                return Ok(Response::ok(self.notices.inhibit(duration_ms, cx)?));
            }
            ThemeCurrent => {
                return Ok(Response::with_data(
                    "active palette",
                    serde_json::to_value(&self.model.read(cx).palette)?,
                ));
            }
            Reload => {
                self.reload(cx)?;
                "configuration reloaded"
            }
            Latency { reset } => return Ok(crate::latency::response(reset)),
            Lock => bail!("session locking is unavailable"),
            Unlock => {
                bail!("unlock requires PAM on the lock screen or caller-authorized login1 recovery")
            }
            _ => bail!("command not implemented by the GPUI daemon"),
        };
        Ok(Response::ok(message))
    }

    fn reload(&mut self, cx: &mut App) -> Result<()> {
        let mut next = AppConfig::load(&self.config_path)?;
        if self.no_animations {
            next.shell.animation_ms = 0;
            next.shell.motion = None;
        }
        let mut theme = next.theme.clone();
        if let Some(saved) = theme::load_override()? {
            theme::apply_override(&mut theme, saved);
        }
        let updates = self.model.update(cx, |s, _| {
            self.tray_runtime.configure(next.tray.enabled, &mut s.tray)
        });
        if let Some((generation, receiver)) = updates {
            services::attach_tray(cx, generation, receiver);
        }
        if next.weather.city != self.config.weather.city
            || next.weather.provider != self.config.weather.provider
        {
            self.weather_poller.reconfigure(
                self.weather_generation.next(),
                next.weather.provider,
                next.weather.city.clone(),
            );
            self.model.update(cx, |s, cx| {
                s.weather = None;
                s.weather_failed = false;
                cx.notify()
            });
        }
        self.notices.reload(&next, &self.model, cx);
        for (_, launcher) in self.launchers.drain() {
            launcher.close(cx);
        }
        self.close_columns(cx);
        for (_, (_, handle)) in self.islands.drain() {
            let _ = handle.get().update(cx, |_, w, _| w.remove_window());
        }
        self.config = next;
        self.update_lock_presentation(cx);
        styles::install(
            cx,
            &self.config_path,
            &self.model.read(cx).palette.clone(),
            self.config.icons.style,
        );
        self.theme_config = theme;
        self.queue_palette(cx);
        self.reconcile(cx);
        Ok(())
    }
}
