//! Rune frontend: the only shell. It speaks the IPC wire protocol and runs the service workers.
mod circles;
mod desktop;
mod desktop_widgets;
pub(crate) mod icons;
mod island;
mod kit;
mod launcher;
mod layers;
mod lock;
mod memory;
mod notices;
mod outputs;
mod routing;
mod services;
mod styles;
mod tray_runtime;
mod tray_ui;
mod ui;
mod voice;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock},
};

use anyhow::{Context as _, Result, bail};
use async_channel::Sender;
use rune::{App, AppSpec, RunOptions, WindowSpec};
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
use outputs::Output;
use ui::{Model, Surface};

struct ShellState {
    locked: bool,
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
    model: Model,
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
    displays: HashMap<String, Output>,
    /// With the generation that opened each, as a new overview may replace one.
    overview_columns: HashMap<String, (Output, Surface<Island>, u64)>,
    column_generation: u64,
    islands: HashMap<String, (Output, Surface<Island>)>,
    launchers: HashMap<String, Launcher>,
    desktop: desktop::Hosts,
    tarragon: Option<Sender<TarragonCommand>>,
    tarragon_plugins: usize,
    tarragon_results: Option<(u64, usize)>,
    notices: Notices,
    tray_runtime: tray_runtime::TrayRuntime,
    voice: Option<voice::Voice>,
    locker: Option<lock::Locker>,
    no_globals: bool,
    no_animations: bool,
}

/// Shell actions, revoked as a whole while the session locks. `lock` owns its state.
static ACTIONS: LazyLock<Arc<tarragon::ActionGate>> = LazyLock::new(Arc::default);

fn actions_blocked() -> bool {
    !ACTIONS.permit().is_current()
}

fn action_permit() -> Option<tarragon::ActionPermit> {
    let permit = ACTIONS.permit();
    permit.is_current().then_some(permit)
}

fn notification_command(command: crate::notifications::NotificationCommand) {
    if let Some(permit) = action_permit() {
        ui::defer(move |shell, _| {
            shell
                .notices
                .command(crate::notifications::NotificationCommand::Scoped(
                    permit,
                    Box::new(command),
                ));
        });
    }
}

/// Run a command from a surface's own controls.
fn request_from_island(command: IpcCommand) {
    let Some(permit) = action_permit() else {
        return;
    };
    ui::defer(move |shell, _| {
        if permit.is_current()
            && let Err(error) = shell.command(command)
        {
            log::warn!("island action: {error:#}");
        }
    });
}

fn workspace_feedback(monitor: String, workspace: i64, permit: tarragon::ActionPermit) {
    ui::post(move |shell, _| {
        if !permit.is_current() {
            return;
        }
        let state = OsdState {
            kind: OsdKind::Workspace,
            value: workspace.clamp(0, 100) as u8,
            muted: false,
            timeout_ms: 900,
        };
        if let Err(error) = shell.osd(&MonitorTarget::Named(monitor), state, true) {
            log::warn!("workspace OSD: {error:#}");
        }
    });
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Overview(args) => crate::overview::run(cli.socket, args),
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
            outputs::verify_compositor()?;
            let socket = ipc::socket_path(cli.socket)?;
            // shortcut: Rune's kept paint panics when a removed region returns, drop this when
            // https://github.com/anomalyco/rune fixes it.
            // SAFETY: no other thread runs yet.
            unsafe { std::env::set_var("RUNE_PAINT_KEEP", "0") };
            let listener = ipc::bind_runtime_socket(&socket)?;
            let (shell, start) = Shell::new(
                listener,
                config_path,
                config,
                test_battery,
                no_global_services,
                no_animations,
            )?;
            let spec = AppSpec::without_init("Mithshell", (1., 1.), |_: &Shell, _| rune::el());
            let app = App::new_with(spec, move || shell)
                .windowless()
                .app_id("mithshell")
                .args([])
                .on_displays(|_, displays| {
                    let outputs = outputs::connected(displays);
                    ui::defer(move |shell, _| shell.reconcile(outputs));
                });
            ui::install(app.handle());
            let requests = start.requests.clone();
            let tarragon = services::attach(start);
            let run = rune::try_run_windows_with_args(RunOptions::default(), [], |displays| {
                let outputs = outputs::connected(displays);
                ui::defer(move |shell, _| {
                    shell.start_lock();
                    services::accept(requests);
                    shell.queue_palette();
                    shell.reconcile(outputs);
                });
                [WindowSpec::from_app("shell", app)]
            })
            .map_err(anyhow::Error::msg);
            if let Some(listener) = tarragon {
                listener.shutdown();
            }
            run.and(ui::failure())
        }
        command => command_client::run(ipc::socket_path(cli.socket)?, command),
    }
}

/// Receivers of the workers that `Shell::new` starts, attached once the shell can be reached.
struct Start {
    no_globals: bool,
    requests: async_channel::Receiver<ipc::IncomingRequest>,
    weather: async_channel::Receiver<(u64, Option<WeatherState>)>,
    search: async_channel::Receiver<tarragon::TarragonEvent>,
    notices: async_channel::Receiver<crate::notifications::NotificationEvent>,
    tray: Option<(u64, async_channel::Receiver<Vec<TrayItem>>)>,
    tarragon: Option<tarragon::Listener>,
}

impl Shell {
    fn new(
        listener: std::os::unix::net::UnixListener,
        config_path: PathBuf,
        mut config: AppConfig,
        test_battery: Option<u8>,
        no_globals: bool,
        no_animations: bool,
    ) -> Result<(Self, Start)> {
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
        styles::install(&config_path, &fallback, config.icons.style);
        let model = Model::install(ShellState {
            locked: false,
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
        let voice = voice::Voice::start(&config, no_globals, !no_animations);
        let shell = Self {
            model,
            notification_focus: Default::default(),
            config_path,
            config,
            theme_config,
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
            column_generation: 0,
            launchers: HashMap::new(),
            desktop: Default::default(),
            tarragon: tarragon.as_ref().map(|worker| worker.sender.clone()),
            tarragon_plugins: 0,
            tarragon_results: None,
            notices,
            tray_runtime,
            voice,
            locker: None,
            no_globals,
            no_animations,
        };
        Ok((
            shell,
            Start {
                no_globals,
                requests: incoming,
                weather: weather_rx,
                search: search_rx,
                notices: notice_rx,
                tray: tray_updates,
                tarragon,
            },
        ))
    }

    /// Rune must be connected to the compositor.
    fn start_lock(&mut self) {
        if self.no_globals || !lock::supported() {
            return;
        }
        let palette = self.model.read().palette.clone();
        self.locker = Some(lock::Locker::start(&self.config, &palette));
        self.set_lock_blocked(actions_blocked());
        self.update_lock_presentation();
    }

    /// The locker calls this whenever `ACTIONS` closes or opens.
    fn set_lock_blocked(&mut self, blocked: bool) {
        if self.model.read().locked == blocked {
            return;
        }
        self.model.update(|state| {
            state.locked = blocked;
            if blocked {
                state.pending_volume.clear();
            }
        });
        if blocked {
            self.overview_columns.clear();
            if self.theme_commit_pending {
                self.queue_palette();
            }
            for (_, launcher) in self.launchers.drain() {
                launcher.close();
            }
        }
        for (_, island) in self.islands.values() {
            island.update(Island::lock_changed);
        }
        if let Some(voice) = &mut self.voice {
            voice.set_locked(blocked, &self.displays);
        }
        self.sync_notices();
    }

    fn update_lock_presentation(&mut self) {
        if let Some(locker) = &mut self.locker {
            let state = self.model.read();
            locker.set_presentation(lock::Presentation::new(
                &self.config,
                &state.palette,
                &state.system,
                state.weather.as_ref(),
            ));
        }
    }

    fn reconcile(&mut self, displays: HashMap<String, Output>) {
        if let Some(locker) = &mut self.locker {
            locker.outputs();
        }
        self.launchers.retain(|name, launcher| {
            let kept = displays.get(name).is_some_and(|output| {
                self.displays
                    .get(name)
                    .is_some_and(|old| old.id == output.id)
            });
            if !kept {
                launcher.close();
            }
            kept
        });
        self.overview_columns.retain(|name, (output, ..)| {
            displays
                .get(name)
                .is_some_and(|display| display.id == output.id)
        });
        launcher::retain_outputs(|id| displays.values().any(|output| output.id == *id));
        let mut available = displays.clone();
        self.displays = displays;
        available.retain(|name, _| self.config.shell.shows_on(name));
        self.islands.retain(|name, (output, island)| {
            let Some(display) = available.get(name).filter(|d| d.id == output.id) else {
                return false;
            };
            if output.size != display.size {
                output.size = display.size;
                island.update(|island| island.resize_for_output(display.size));
            }
            true
        });
        self.desktop
            .reconcile(&self.config, &self.config_path, &available);
        for (name, output) in available {
            if !self.islands.contains_key(&name) {
                let island = island::open(&output, &name, &self.config);
                self.islands.insert(name, (output, island));
            }
        }
        if let Some(voice) = &mut self.voice {
            voice.displays_changed(&self.displays);
        }
        self.sync_notices();
    }

    /// Reads the launchers that survive: call it when one opened, closed or detached.
    fn sync_notices(&mut self) {
        self.launchers.retain(|_, launcher| launcher.is_alive());
        let locked = self.model.read().locked;
        let outputs: Vec<_> = self
            .islands
            .iter()
            .filter(|_| !locked)
            .map(|(name, (output, _))| {
                (
                    name.clone(),
                    output.clone(),
                    self.launchers.contains_key(name),
                )
            })
            .collect();
        self.notices.sync(&self.config, &outputs);
    }

    fn targets(&self, target: &MonitorTarget, routing: Option<Urgency>) -> Result<Vec<String>> {
        routing::target_names(
            &self.model.read().hyprland,
            &self.islands,
            target,
            routing.map(|urgency| (&self.config.notifications, urgency)),
        )
    }

    fn search(&mut self, target: &MonitorTarget) -> Result<()> {
        if !self.model.read().tarragon_connected {
            bail!("TarraGon is not connected");
        }
        let sender = self.tarragon.clone().context("TarraGon is disabled")?;
        let names =
            routing::target_names(&self.model.read().hyprland, &self.displays, target, None)?;
        for name in names {
            if self.launchers.get(&name).is_some_and(Launcher::present) {
                continue;
            }
            let island = self.islands.get(&name).map(|(_, island)| island);
            let launcher = match (self.config.launcher.presentation, island) {
                (config::LauncherPresentation::Integrated, Some(island)) => {
                    Launcher::mount(island, sender.clone(), &self.config.shell)
                }
                _ => {
                    let output = &self.displays[&name];
                    let launcher =
                        Launcher::open(output, &name, island, sender.clone(), &self.config);
                    if let Some(island) = island {
                        island.update(|island| island.show(Page::Compact));
                    }
                    launcher
                }
            };
            self.launchers.insert(name, launcher);
        }
        self.sync_notices();
        Ok(())
    }

    fn osd(&self, target: &MonitorTarget, state: OsdState, route_from_source: bool) -> Result<()> {
        anyhow::ensure!(!actions_blocked(), "session lock is active");
        let policy =
            (route_from_source && self.config.osd.follow_notifications).then_some(Urgency::Normal);
        for name in self.targets(target, policy)? {
            let launcher_open = self.launchers.get(&name).is_some_and(Launcher::is_open);
            let state = state.clone();
            self.islands[&name].1.update(|island| {
                island.show(Page::Osd {
                    state,
                    launcher_open,
                })
            });
        }
        Ok(())
    }

    fn command(&mut self, command: IpcCommand) -> Result<Response> {
        use IpcCommand::*;
        anyhow::ensure!(
            !actions_blocked()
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
                    .map(|(name, (_, island))| {
                        let launcher = self.launchers.get(name);
                        let search_open = launcher.is_some_and(Launcher::is_open);
                        let detached = search_open && launcher.is_some_and(Launcher::is_detached);
                        let mut window = island.read().debug_state();
                        window["search_visible"] = json!(
                            search_open
                                && !detached
                                && self.config.launcher.presentation
                                    == config::LauncherPresentation::Independent
                        );
                        window["search_open"] = json!(search_open);
                        window["launcher_detached"] = json!(detached);
                        let (queued, toasts) = self.notices.output_counts(name);
                        window["notification_queued"] = queued.into();
                        window["notification_toasts"] = toasts.into();
                        (name.clone(), window)
                    })
                    .collect();
                let state = self.model.read();
                let mut status = json!({
                    "backend":"rune", "config":self.config_path, "windows":windows,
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
                    status.as_object_mut().unwrap().extend(locker.status());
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
                    routing::target_names(&self.model.read().hyprland, &hosts, monitor, None)?
                } else {
                    self.targets(monitor, None)?
                };
                for name in names {
                    // A closing launcher stays registered so a reopen revives it.
                    let launcher = self.launchers.get(&name);
                    let search_open = launcher.is_some_and(Launcher::is_open);
                    if let Some(launcher) = launcher {
                        launcher.dismiss();
                    }
                    let Some((_, island)) = self.islands.get(&name) else {
                        continue;
                    };
                    island.update(|island| match command {
                        Toggle { .. } if !search_open => island.toggle(),
                        Weather { .. } => island.show(Page::Weather),
                        Open { .. } => island.show(Page::Dashboard),
                        _ => island.show(Page::Compact),
                    });
                }
                self.sync_notices();
                match command {
                    Toggle { .. } => "dashboard toggled",
                    Weather { .. } => "weather forecast opened",
                    Open { .. } => "dashboard opened",
                    _ => "island collapsed",
                }
            }
            Search { monitor } => {
                self.search(&monitor)?;
                "TarraGon search opened"
            }
            Osd {
                monitor,
                kind,
                value,
                timeout_ms,
            } => {
                let feedback = {
                    let state = self.model.read();
                    routing::osd_feedback(kind, value, timeout_ms, &state.system, &state.hyprland)
                };
                self.osd(&monitor, feedback, monitor == MonitorTarget::Focused)?;
                return Ok(Response::ok(format!("{kind:?} OSD shown")));
            }
            ToggleWidgets => self.desktop.toggle(&self.config.shell),
            Inhibit { duration_ms } => {
                return Ok(Response::ok(self.notices.inhibit(duration_ms)?));
            }
            ThemeCurrent => {
                return Ok(Response::with_data(
                    "active palette",
                    serde_json::to_value(&self.model.read().palette)?,
                ));
            }
            Reload => {
                self.reload()?;
                "configuration reloaded"
            }
            Latency { reset } => return Ok(crate::latency::response(reset)),
            Lock => bail!("session locking is unavailable"),
            Unlock => {
                bail!("unlock requires PAM on the lock screen or caller-authorized login1 recovery")
            }
            _ => bail!("command not implemented by the daemon"),
        };
        Ok(Response::ok(message))
    }

    fn reload(&mut self) -> Result<()> {
        let mut next = AppConfig::load(&self.config_path)?;
        if self.no_animations {
            next.shell.animation_ms = 0;
            next.shell.motion = None;
        }
        let mut theme = next.theme.clone();
        if let Some(saved) = theme::load_override()? {
            theme::apply_override(&mut theme, saved);
        }
        let updates = self
            .model
            .update_quietly(|s| self.tray_runtime.configure(next.tray.enabled, &mut s.tray));
        if let Some((generation, receiver)) = updates {
            services::attach_tray(generation, receiver);
        }
        if next.weather.city != self.config.weather.city
            || next.weather.provider != self.config.weather.provider
        {
            self.weather_poller.reconfigure(
                self.weather_generation.next(),
                next.weather.provider,
                next.weather.city.clone(),
            );
            self.model.update(|s| {
                s.weather = None;
                s.weather_failed = false;
            });
        }
        self.notices.reload(&next);
        for (_, launcher) in self.launchers.drain() {
            launcher.close();
        }
        self.overview_columns.clear();
        self.islands.clear();
        self.config = next;
        self.update_lock_presentation();
        styles::install(
            &self.config_path,
            &self.model.read().palette,
            self.config.icons.style,
        );
        self.theme_config = theme;
        self.queue_palette();
        self.reconcile(self.displays.clone());
        Ok(())
    }
}
