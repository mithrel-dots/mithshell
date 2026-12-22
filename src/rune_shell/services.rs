use async_channel::Receiver;

use super::{ui, *};
use crate::{
    hyprland::{self, HyprlandUpdate},
    ipc::{IncomingRequest, RequestLifetime},
    kdeconnect, media,
    notifications::NotificationEvent,
    state::BrightnessState,
    steam_controller,
    tarragon::TarragonEvent,
    telemetry,
};

/// Handle each event on the shell. The next one is only taken once the shell saw the last, so a
/// bounded channel keeps its meaning.
pub(super) fn listen<T: Send + 'static>(
    receiver: Receiver<T>,
    handle: impl Fn(&mut Shell, T) + Send + Sync + 'static,
) {
    let handle = Arc::new(handle);
    ui::detach(async move {
        while let Ok(value) = receiver.recv().await {
            let handle = handle.clone();
            if ui::ask(move |shell, _| handle(shell, value))
                .await
                .is_none()
            {
                break;
            }
        }
    });
}

pub(super) fn attach_tray(generation: u64, receiver: Receiver<Vec<TrayItem>>) {
    listen(receiver, move |shell, items| {
        if shell.tray_runtime.accepts(generation) {
            shell.model.update(|s| s.tray = items);
        }
    });
}

async fn serve(request: IncomingRequest) {
    request
        .dispatch(async |command, lifetime| {
            dispatch(command, lifetime)
                .await
                .unwrap_or_else(|err| Response::error(format!("{err:#}")))
        })
        .await;
}

/// Answer the command line. Only once the lock knows whether the session is locked: after a crash
/// it may still be.
pub(super) fn accept(requests: Receiver<IncomingRequest>) {
    ui::detach(async move {
        while let Ok(request) = requests.recv().await {
            ui::detach(serve(request));
        }
    });
}

pub(super) fn attach(start: Start) -> Option<tarragon::Listener> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        let (tx, rx) = async_channel::unbounded();
        hyprland::start_listener(tx);
        listen(rx, |shell, event| match event {
            HyprlandUpdate::Snapshot(snapshot, focus) => {
                shell.notification_focus = focus;
                shell.model.update(|s| {
                    s.hyprland = snapshot;
                });
            }
            HyprlandUpdate::Unavailable(message) => log::warn!("Hyprland IPC: {message}"),
        });
    }
    let (tx, rx) = async_channel::unbounded();
    system::start_poller(tx);
    listen(rx, |shell, snapshot| {
        shell.system_cache.update(snapshot);
        shell.publish_system(true);
    });
    let (tx, rx) = async_channel::unbounded();
    steam_controller::start_listener(tx);
    listen(rx, |shell, controllers| {
        shell.model.update(|s| {
            s.steam_controllers = controllers;
        });
    });
    let (tx, rx) = async_channel::unbounded();
    system::start_audio_listener(tx);
    listen(rx, |shell, audio| {
        shell.system_cache.update_audio(audio);
        shell.publish_system(true);
        if shell.model.read().pending_volume.consume(audio.percent) {
            return;
        }
        let state = OsdState {
            kind: OsdKind::Volume,
            value: audio.percent,
            muted: audio.muted,
            timeout_ms: 1500,
        };
        if let Err(err) = shell.osd(&MonitorTarget::Focused, state, true) {
            log::debug!("volume OSD: {err}");
        }
    });
    let (tx, rx) = async_channel::bounded(1);
    telemetry::start_sampler(tx, rx.clone());
    listen(rx, |shell, hardware| {
        shell.system_cache.update_hardware(hardware);
        let visible = shell
            .islands
            .values()
            .any(|(_, island)| island.read().hardware_visible());
        shell.publish_system(
            !shell.overview_columns.is_empty() || visible || shell.config.desktop_widgets.system,
        );
    });
    let (tx, rx) = async_channel::unbounded();
    media::start_listener(tx);
    listen(rx, |shell, media| {
        shell.model.update(|s| {
            s.media = media;
            s.media_observed_at = std::time::Instant::now();
        })
    });
    let (tx, rx) = async_channel::bounded(2);
    media::start_visualizer(tx);
    listen(rx, |shell, levels| {
        let shown = shell.model.update_quietly(|s| {
            let changed = levels != s.visualizer;
            s.visualizer = levels;
            changed && s.media.is_some()
        });
        if shown && shell.config.media.visualizer {
            shell.model.notify();
        }
    });
    listen(start.weather, |shell, (generation, forecast)| {
        if shell.weather_generation.accepts(generation) {
            shell.model.update(|s| {
                s.weather_failed = forecast.is_none();
                if forecast.is_some() {
                    s.weather = forecast;
                }
            });
            shell.update_lock_presentation();
        }
    });
    if !start.no_globals {
        let (tx, rx) = async_channel::unbounded();
        kdeconnect::start_listener(tx);
        listen(rx, |shell, phones| {
            shell.model.update(|s| {
                s.phones = phones;
            })
        });
        listen(start.search, |shell, event| {
            match &event {
                TarragonEvent::Connection { connected, .. } => {
                    if !connected {
                        shell.tarragon_results = None;
                    }
                    if shell.model.read().tarragon_connected != *connected {
                        shell.model.update(|s| s.tarragon_connected = *connected);
                    }
                }
                TarragonEvent::Status(status) => shell.tarragon_plugins = status.plugins.len(),
                TarragonEvent::Results(results) => {
                    shell.tarragon_results = Some((results.submission, results.list.len()));
                }
                TarragonEvent::QueryError { submission, .. }
                    if shell
                        .tarragon_results
                        .is_some_and(|(id, _)| id == *submission) =>
                {
                    shell.tarragon_results = None;
                }
                TarragonEvent::Reload { success: true, .. } => {
                    if let Some(sender) = &shell.tarragon {
                        let _ = sender.try_send(TarragonCommand::Status);
                    }
                }
                _ => {}
            }
            launcher::action_settled(&event);
            shell.launchers.retain(|_, launcher| {
                launcher.handle_event(&event);
                launcher.is_alive()
            });
        });
        listen(start.notices, |shell, event| {
            let names = match &event {
                NotificationEvent::Show(_) if actions_blocked() => Vec::new(),
                NotificationEvent::Show(n) => routing::notification_route(
                    &shell.model.read().hyprland,
                    &shell.notification_focus,
                    &shell.islands,
                    n.urgency,
                )
                .and_then(|(target, urgency)| shell.targets(&target, urgency))
                .unwrap_or_default(),
                NotificationEvent::Closed { .. } => Vec::new(),
            };
            let outputs: Vec<_> = names
                .into_iter()
                .map(|name| {
                    let output = shell.islands[&name].0.clone();
                    (name, output)
                })
                .collect();
            shell
                .notices
                .event(event, &outputs, &shell.config.notifications);
        });
    }
    if let Some((generation, receiver)) = start.tray {
        attach_tray(generation, receiver);
    }
    let (tx, rx) = async_channel::unbounded();
    let (initial_tx, initial_rx) = async_channel::bounded(1);
    // Keep compositor and sleep-lock dispatch available during desktop discovery.
    ui::set_reduce_motion(true);
    std::thread::spawn(move || theme::desktop::watch_settings(tx, initial_tx));
    ui::detach(async move {
        let reduced = initial_rx.recv().await.unwrap_or_default();
        ui::post(move |_, _| ui::set_reduce_motion(reduced));
        while rx.recv().await.is_ok() {
            // One palette change for a generator's write/rename burst.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            while rx.try_recv().is_ok() {}
            let reduced = ui::background(theme::desktop::reduce_motion).await;
            ui::post(move |shell, _| {
                ui::set_reduce_motion(reduced.unwrap_or_default());
                shell.refresh_gtk_palette();
            });
        }
    });
    start.tarragon
}

impl Shell {
    fn publish_system(&mut self, visible: bool) {
        let system = self.system_cache.snapshot().clone();
        self.model.update_quietly(|s| s.system = system);
        if visible {
            self.model.notify();
            self.update_lock_presentation();
        }
    }

    pub(super) fn show_brightness(&mut self, brightness: Option<BrightnessState>) {
        self.system_cache.update_brightness(brightness);
        self.publish_system(true);
    }

    fn refresh_gtk_palette(&mut self) {
        if self.theme_commit_pending {
            self.gtk_refresh_deferred = true;
        } else if self.theme_config.engine == config::PaletteEngine::Gtk {
            self.queue_palette();
        }
    }

    fn begin_palette(&mut self, commit: bool) -> u64 {
        self.theme_pending = true;
        self.theme_commit_pending = commit;
        self.theme_error = None;
        self.theme_generation.next()
    }

    pub(super) fn queue_palette(&mut self) {
        let config = self.theme_config.clone();
        let generation = self.begin_palette(false);
        ui::detach(async move {
            if let Err(err) = apply_palette(generation, config, None).await {
                log::warn!("palette: {err:#}");
            }
        });
    }

    fn accept_palette(
        &mut self,
        generation: u64,
        generated: Result<Palette>,
        config: ThemeConfig,
        commit: Option<(bool, RequestLifetime)>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.theme_generation.accepts(generation),
            "theme change superseded"
        );
        self.theme_pending = false;
        self.theme_commit_pending = false;
        if std::mem::take(&mut self.gtk_refresh_deferred) {
            // Run after the IPC commit, using the engine and overrides it actually accepted.
            ui::post(|shell, _| shell.refresh_gtk_palette());
        }
        let palette = generated.inspect_err(|e| self.theme_error = Some(format!("{e:#}")))?;
        if let Some((save, lifetime)) = commit {
            anyhow::ensure!(!actions_blocked(), "session lock is active");
            let saved = save.then(|| theme::ThemeOverride {
                source: config.source.clone(),
                mode: config.mode,
            });
            theme::commit_override(saved.as_ref(), || {
                anyhow::ensure!(
                    lifetime.is_valid(),
                    "theme request expired or disconnected before commit"
                );
                Ok(())
            })
            .inspect_err(|e| self.theme_error = Some(format!("{e:#}")))?;
            self.theme_config = config;
        }
        self.theme_error = theme::export_palette(&palette)
            .err()
            .map(|e| format!("palette export failed: {e:#}"));
        styles::set_palette(&palette);
        self.model.update(|s| s.palette = palette);
        self.update_lock_presentation();
        Ok(())
    }

    fn open_column(&mut self, monitor: &str) -> Result<()> {
        anyhow::ensure!(!actions_blocked(), "session locked");
        let output = self
            .displays
            .get(monitor)
            .context("overview output disconnected")?
            .clone();
        anyhow::ensure!(self.config.overview.widgets, "overview widgets disabled");
        let column = island::open_column(&output, monitor, &self.config);
        self.column_generation += 1;
        self.overview_columns
            .insert(monitor.to_owned(), (output, column, self.column_generation));
        Ok(())
    }
}

async fn apply_palette(
    generation: u64,
    config: ThemeConfig,
    commit: Option<(bool, RequestLifetime)>,
) -> Result<()> {
    let request = config.clone();
    let generated = ui::background(move || theme::generate(&request))
        .await
        .context("theme generation stopped")?;
    ui::ask(move |shell, _| shell.accept_palette(generation, generated, config, commit))
        .await
        .context(STOPPED)?
}

const STOPPED: &str = "the shell stopped";

/// Close the column when the overview that asked for it disconnects.
async fn follow_overview(monitor: String, generation: u64, peer: ipc::OverviewPeer) {
    while peer.connected() {
        tokio::time::sleep(std::time::Duration::from_millis(16)).await;
    }
    // A replacement may already own the same output.
    let name = monitor.clone();
    let closing = ui::ask(move |shell, _| {
        let (_, column, current) = shell.overview_columns.get(&name)?;
        (*current == generation).then(|| column.update(island::Island::close_column))
    });
    let Some(Some(time)) = closing.await else {
        return;
    };
    tokio::time::sleep(time).await;
    let closed = ui::ask(move |shell, _| {
        let current = shell.overview_columns.get(&monitor);
        if current.is_some_and(|(_, _, current)| *current == generation) {
            shell.overview_columns.remove(&monitor);
        }
    });
    closed.await;
}

async fn dispatch(command: IpcCommand, lifetime: &RequestLifetime) -> Result<Response> {
    use IpcCommand::*;
    let (job, message) = match command {
        OverviewSettings => {
            let settings = ui::ask(|shell, _| json!(shell.config.overview)).await;
            return Ok(Response::with_data(
                "overview settings",
                settings.context(STOPPED)?,
            ));
        }
        OverviewColumn { monitor } => {
            let peer = lifetime.overview_peer()?;
            let name = monitor.clone();
            let generation = ui::ask(move |shell, _| {
                shell.open_column(&name)?;
                Ok::<_, anyhow::Error>(shell.column_generation)
            })
            .await
            .context(STOPPED)??;
            ui::detach(follow_overview(monitor, generation, peer));
            return Ok(Response::ok("overview column opened"));
        }
        Lock => {
            let reply = ui::ask(|shell, _| {
                let locker = shell.locker.as_mut().context(
                    "session locking unavailable: requires global services and ext-session-lock-v1",
                )?;
                locker.request_lock()
            })
            .await
            .context(STOPPED)??;
            tokio::time::timeout(lifetime.remaining(), reply.recv())
                .await
                .context("compositor lock acknowledgement timed out")?
                .context("lock controller stopped")?
                .map_err(anyhow::Error::msg)?;
            return Ok(Response::ok("session locked"));
        }
        ThemeSet { .. } | ThemeMode { .. } | ThemeReset => {
            ui::ask(move |shell, _| shell.theme_command(command))
                .await
                .context(STOPPED)??
        }
        other => {
            return ui::ask(move |shell, _| shell.command(other))
                .await
                .context(STOPPED)?;
        }
    };
    if let Some((generation, config, save)) = job {
        apply_palette(generation, config, Some((save, lifetime.clone()))).await?;
    }
    Ok(Response::ok(message))
}

type PaletteJob = (u64, ThemeConfig, bool);

impl Shell {
    fn theme_command(&mut self, command: IpcCommand) -> Result<(Option<PaletteJob>, &'static str)> {
        use IpcCommand::*;
        anyhow::ensure!(!actions_blocked(), "session lock is active");
        let mut config = self.theme_config.clone();
        let (save, message) = match command {
            ThemeSet {
                source,
                mode,
                persist,
            } => {
                config.source = source;
                if let Some(mode) = mode {
                    config.mode = mode
                };
                if persist {
                    (Some(true), "theme override saved")
                } else {
                    (None, "theme generation started")
                }
            }
            ThemeMode { mode, persist } => {
                config.mode = mode;
                (persist.then_some(true), "theme mode updated")
            }
            ThemeReset => {
                config = AppConfig::load(&self.config_path)?.theme;
                (Some(false), "theme override reset")
            }
            _ => unreachable!(),
        };
        let job = if let Some(save) = save {
            Some((self.begin_palette(true), config, save))
        } else {
            self.theme_config = config;
            self.queue_palette();
            None
        };
        Ok((job, message))
    }
}
