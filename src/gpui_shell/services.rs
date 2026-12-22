use async_channel::Receiver;
use gpui::{AppContext, AsyncApp};

use super::*;
use crate::{
    hyprland::{self, HyprlandUpdate},
    ipc::{IncomingRequest, RequestLifetime},
    kdeconnect, media,
    notifications::NotificationEvent,
    steam_controller,
    tarragon::TarragonEvent,
    telemetry,
};

fn listen<T: 'static>(
    cx: &App,
    receiver: Receiver<T>,
    mut handle: impl FnMut(&mut Shell, T, &mut App) + 'static,
) {
    cx.spawn(async move |cx| {
        while let Ok(value) = receiver.recv().await {
            cx.update_global::<Shell, _>(|shell, cx| handle(shell, value, cx));
        }
    })
    .detach();
}

pub(super) fn attach_tray(cx: &App, generation: u64, receiver: Receiver<Vec<TrayItem>>) {
    listen(cx, receiver, move |shell, items, cx| {
        if shell.tray_runtime.accepts(generation) {
            shell.model.update(cx, |s, cx| {
                s.tray = items;
                cx.notify()
            });
        }
    });
}

pub(super) fn attach(
    cx: &mut App,
    no_globals: bool,
    requests: Receiver<IncomingRequest>,
    weather_rx: Receiver<(u64, Option<WeatherState>)>,
    search_rx: Receiver<TarragonEvent>,
    notice_rx: Receiver<NotificationEvent>,
) {
    cx.spawn(async move |cx| {
        while let Ok(request) = requests.recv().await {
            cx.spawn(async move |cx| {
                request
                    .dispatch(async |command, lifetime| {
                        dispatch(command, lifetime, cx)
                            .await
                            .unwrap_or_else(|err| Response::error(format!("{err:#}")))
                    })
                    .await;
            })
            .detach();
        }
    })
    .detach();
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        let (tx, rx) = async_channel::unbounded();
        hyprland::start_listener(tx);
        listen(cx, rx, |shell, event, cx| match event {
            HyprlandUpdate::Snapshot(snapshot, focus) => {
                shell.notification_focus = focus;
                shell.model.update(cx, |s, cx| {
                    s.hyprland = snapshot;
                    cx.notify()
                });
            }
            HyprlandUpdate::Unavailable(message) => log::warn!("Hyprland IPC: {message}"),
        });
    }
    let (tx, rx) = async_channel::unbounded();
    system::start_poller(tx);
    listen(cx, rx, |shell, snapshot, cx| {
        shell.system_cache.update(snapshot);
        shell.publish_system(true, cx);
    });
    let (tx, rx) = async_channel::unbounded();
    steam_controller::start_listener(tx);
    listen(cx, rx, |shell, controllers, cx| {
        shell.model.update(cx, |s, cx| {
            s.steam_controllers = controllers;
            cx.notify()
        });
    });
    let (tx, rx) = async_channel::unbounded();
    system::start_audio_listener(tx);
    listen(cx, rx, |shell, audio, cx| {
        shell.system_cache.update_audio(audio);
        shell.publish_system(true, cx);
        if shell.model.read(cx).pending_volume.consume(audio.percent) {
            return;
        }
        let state = OsdState {
            kind: OsdKind::Volume,
            value: audio.percent,
            muted: audio.muted,
            timeout_ms: 1500,
        };
        if let Err(err) = shell.osd(&MonitorTarget::Focused, state, true, cx) {
            log::debug!("volume OSD: {err}");
        }
    });
    let (tx, rx) = async_channel::bounded(1);
    telemetry::start_sampler(tx, rx.clone());
    listen(cx, rx, |shell, hardware, cx| {
        shell.system_cache.update_hardware(hardware);
        let visible = shell
            .islands
            .values()
            .any(|(_, handle)| handle.get().read(cx).is_ok_and(Island::hardware_visible));
        shell.publish_system(
            !shell.overview_columns.is_empty() || visible || shell.config.desktop_widgets.system,
            cx,
        );
    });
    let (tx, rx) = async_channel::unbounded();
    media::start_listener(tx);
    listen(cx, rx, |shell, media, cx| {
        shell.model.update(cx, |s, cx| {
            s.media = media;
            s.media_observed_at = std::time::Instant::now();
            cx.notify()
        })
    });
    let (tx, rx) = async_channel::bounded(2);
    media::start_visualizer(tx);
    listen(cx, rx, |shell, levels, cx| {
        shell.model.update(cx, |s, cx| {
            if levels != s.visualizer {
                s.visualizer = levels;
                if s.media.is_some() && shell.config.media.visualizer {
                    cx.notify();
                }
            }
        })
    });
    listen(cx, weather_rx, |shell, (generation, forecast), cx| {
        if shell.weather_generation.accepts(generation) {
            shell.model.update(cx, |s, cx| {
                s.weather_failed = forecast.is_none();
                if forecast.is_some() {
                    s.weather = forecast;
                }
                cx.notify()
            });
            shell.update_lock_presentation(cx);
        }
    });
    if !no_globals {
        let (tx, rx) = async_channel::unbounded();
        kdeconnect::start_listener(tx);
        listen(cx, rx, |shell, phones, cx| {
            shell.model.update(cx, |s, cx| {
                s.phones = phones;
                cx.notify()
            })
        });
        listen(cx, search_rx, |shell, event, cx| {
            match &event {
                TarragonEvent::Connection { connected, .. } => {
                    if !connected {
                        shell.tarragon_results = None;
                    }
                    shell.model.update(cx, |s, cx| {
                        if s.tarragon_connected != *connected {
                            s.tarragon_connected = *connected;
                            cx.notify();
                        }
                    });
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
                launcher.handle_event(cx, &event);
                launcher.is_open(cx)
            });
        });
        listen(cx, notice_rx, |shell, event, cx| {
            let names = match &event {
                NotificationEvent::Show(_) if shell.blocks_actions(cx) => Vec::new(),
                NotificationEvent::Show(n) => routing::notification_route(
                    &shell.model.read(cx).hyprland,
                    &shell.notification_focus,
                    &shell.islands,
                    n.urgency,
                )
                .and_then(|(target, urgency)| shell.targets(&target, urgency, cx))
                .unwrap_or_default(),
                NotificationEvent::Closed { .. } => Vec::new(),
            };
            let outputs: Vec<_> = names
                .into_iter()
                .map(|name| {
                    let id = shell.islands[&name].0;
                    (name, id)
                })
                .collect();
            shell.notices.event(
                event,
                &outputs,
                &shell.config.notifications,
                &shell.model,
                cx,
            );
        });
    }
    let (tx, rx) = async_channel::unbounded();
    let (initial_tx, initial_rx) = async_channel::bounded(1);
    // Keep compositor and sleep-lock dispatch available during desktop discovery.
    cx.set_reduce_motion(true);
    std::thread::spawn(move || theme::desktop::watch_settings(tx, initial_tx));
    cx.spawn(async move |cx| {
        let reduced = initial_rx.recv().await.unwrap_or_default();
        cx.update(|cx| cx.set_reduce_motion(reduced));
        while rx.recv().await.is_ok() {
            // One palette change for a generator's write/rename burst.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(150))
                .await;
            while rx.try_recv().is_ok() {}
            let reduced = cx
                .background_executor()
                .spawn(async { theme::desktop::reduce_motion() })
                .await;
            cx.update_global::<Shell, _>(|shell, cx| {
                cx.set_reduce_motion(reduced);
                shell.refresh_gtk_palette(cx);
            });
        }
    })
    .detach();
}

impl Shell {
    fn publish_system(&self, visible: bool, cx: &mut App) {
        self.model.update(cx, |s, cx| {
            s.system = self.system_cache.snapshot().clone();
            if visible {
                cx.notify();
            }
        });
        if visible {
            self.update_lock_presentation(cx);
        }
    }

    fn refresh_gtk_palette(&mut self, cx: &App) {
        if self.theme_commit_pending {
            self.gtk_refresh_deferred = true;
        } else if self.theme_config.engine == config::PaletteEngine::Gtk {
            self.queue_palette(cx);
        }
    }

    fn begin_palette(&mut self, commit: bool) -> u64 {
        self.theme_pending = true;
        self.theme_commit_pending = commit;
        self.theme_error = None;
        self.theme_generation.next()
    }

    pub(super) fn queue_palette(&mut self, cx: &App) {
        let config = self.theme_config.clone();
        let generation = self.begin_palette(false);
        cx.spawn(async move |cx| {
            if let Err(err) = apply_palette(cx, generation, config, None).await {
                log::warn!("GPUI palette: {err:#}");
            }
        })
        .detach();
    }
}

async fn apply_palette(
    cx: &mut AsyncApp,
    generation: u64,
    config: ThemeConfig,
    commit: Option<(bool, &RequestLifetime)>,
) -> Result<()> {
    let request = config.clone();
    let generated = cx
        .background_spawn(async move { theme::generate(&request) })
        .await;
    cx.update_global::<Shell, _>(|shell, cx| {
        anyhow::ensure!(
            shell.theme_generation.accepts(generation),
            "theme change superseded"
        );
        shell.theme_pending = false;
        shell.theme_commit_pending = false;
        if std::mem::take(&mut shell.gtk_refresh_deferred) {
            // Run after the IPC commit, using the engine and overrides it actually accepted.
            cx.defer(|cx| cx.update_global::<Shell, _>(|shell, cx| shell.refresh_gtk_palette(cx)));
        }
        let palette = generated.inspect_err(|e| shell.theme_error = Some(format!("{e:#}")))?;
        if let Some((save, lifetime)) = commit {
            anyhow::ensure!(!shell.blocks_actions(cx), "session lock is active");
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
            .inspect_err(|e| shell.theme_error = Some(format!("{e:#}")))?;
            shell.theme_config = config;
        }
        shell.theme_error = theme::export_palette(&palette)
            .err()
            .map(|e| format!("palette export failed: {e:#}"));
        styles::set_palette(cx, &palette);
        shell.model.update(cx, |s, cx| {
            s.palette = palette;
            cx.notify()
        });
        shell.update_lock_presentation(cx);
        Ok(())
    })
}

async fn dispatch(
    command: IpcCommand,
    lifetime: &RequestLifetime,
    cx: &mut AsyncApp,
) -> Result<Response> {
    use IpcCommand::*;
    let (job, message) = match command {
        OverviewSettings => {
            return cx.update(|cx| {
                Ok(Response::with_data(
                    "overview settings",
                    json!(cx.global::<Shell>().config.overview),
                ))
            });
        }
        OverviewColumn { monitor } => {
            let peer = lifetime.overview_peer()?;
            return cx.update(|cx| {
                let shell = cx.global::<Shell>();
                anyhow::ensure!(!shell.blocks_actions(cx), "session locked");
                let display = *shell
                    .displays
                    .get(&monitor)
                    .context("overview output disconnected")?;
                anyhow::ensure!(shell.config.overview.widgets, "overview widgets disabled");
                let config = shell.config.clone();
                let model = shell.model.clone();
                let handle = island::open_column(cx, display, monitor.clone(), &config, model)?;
                cx.update_global::<Shell, _>(|shell, cx| {
                    if let Some((_, old)) = shell
                        .overview_columns
                        .insert(monitor.clone(), (display, handle.clone()))
                    {
                        let _ = old.get().update(cx, |_, w, _| w.remove_window());
                    }
                });
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(32))
                            .await;
                        if !cx.update_global::<Shell, _>(|shell, cx| {
                            // A replacement may already own the same output.
                            if !shell
                                .overview_columns
                                .get(&monitor)
                                .is_some_and(|(_, h)| std::rc::Rc::ptr_eq(h, &handle))
                            {
                                return false;
                            }
                            if peer.connected() && handle.get().read(cx).is_ok() {
                                return true;
                            }
                            shell.overview_columns.remove(&monitor);
                            let _ = handle.get().update(cx, |_, w, _| w.remove_window());
                            false
                        }) {
                            break;
                        }
                    }
                })
                .detach();
                Ok(Response::ok("overview column opened"))
            });
        }
        Lock => {
            let reply = cx.update(|cx| {
                let locker = cx.global::<Shell>().locker.clone().context(
                    "session locking unavailable: requires global services and ext-session-lock-v1",
                )?;
                locker.update(cx, |locker, cx| locker.request_lock(cx))
            })?;
            let timeout = cx.background_executor().timer(lifetime.remaining());
            let response = match futures_util::future::select(Box::pin(reply.recv()), timeout).await
            {
                futures_util::future::Either::Left((response, _)) => response,
                futures_util::future::Either::Right(_) => {
                    bail!("compositor lock acknowledgement timed out")
                }
            };
            response
                .context("lock controller stopped")?
                .map_err(anyhow::Error::msg)?;
            return Ok(Response::ok("session locked"));
        }
        ThemeSet { .. } | ThemeMode { .. } | ThemeReset => {
            cx.update_global::<Shell, _>(|shell, cx| {
                anyhow::ensure!(!shell.blocks_actions(cx), "session lock is active");
                let mut config = shell.theme_config.clone();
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
                        config = AppConfig::load(&shell.config_path)?.theme;
                        (Some(false), "theme override reset")
                    }
                    _ => unreachable!(),
                };
                let job = if let Some(save) = save {
                    Some((shell.begin_palette(true), config, save))
                } else {
                    shell.theme_config = config;
                    shell.queue_palette(cx);
                    None
                };
                Ok::<_, anyhow::Error>((job, message))
            })?
        }
        other => return cx.update_global::<Shell, _>(|shell, cx| shell.command(other, cx)),
    };
    if let Some((generation, config, save)) = job {
        apply_palette(cx, generation, config, Some((save, lifetime))).await?;
    }
    Ok(Response::ok(message))
}
