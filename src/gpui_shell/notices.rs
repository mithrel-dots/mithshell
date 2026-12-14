//! Presentation for the existing notification worker. No bus connection is
//! opened here, including when running the presenter in isolation.
mod deliveries;
mod toast;

use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use async_channel::{Receiver, Sender};
use gpui::{
    App, AppContext, Context, DisplayId, Entity, Global, Subscription, WeakEntity, WindowHandle,
};
use serde_json::{Value, json};

use super::ShellState;
use crate::{
    config::{AppConfig, NotificationConfig, NotificationPosition},
    notifications::{NotificationCommand, NotificationEvent},
    state::{Notification, NotificationIdentity},
};
use deliveries::{Deliveries, Surface, Surfaces, send};
use toast::{Colors, Style, ToastStack};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PillNotice {
    notice: Rc<Notification>,
    display: DisplayId,
    style: Style,
    pub(super) overlay: bool,
}

struct Presentation {
    pills: HashMap<String, PillNotice>,
    presenter: WeakEntity<Presenter>,
    inhibition: Rc<Cell<Inhibition>>,
}

impl Global for Presentation {}

pub(super) fn pill(connector: &str, cx: &App) -> Option<PillNotice> {
    cx.try_global::<Presentation>()?
        .pills
        .get(connector)
        .cloned()
}

pub(super) fn displayed_inhibition(cx: &App) -> Option<(bool, Option<Duration>)> {
    Some(
        cx.try_global::<Presentation>()?
            .inhibition
            .get()
            .display(SystemTime::now()),
    )
}

fn hover(
    display: DisplayId,
    target: NotificationIdentity,
    surface: Surface,
    entered: bool,
    cx: &mut App,
) {
    let Some(presentation) = cx.try_global::<Presentation>() else {
        return;
    };
    let presenter = presentation.presenter.clone();
    let _ = presenter.update(cx, |p, _| {
        if p.deliveries
            .hover(display, target, surface, entered, Instant::now())
        {
            p.arm();
        }
    });
}

pub(super) struct Notices {
    commands: Sender<NotificationCommand>,
    presenter: Option<Entity<Presenter>>,
    inhibition: Rc<Cell<Inhibition>>,
}

impl Notices {
    pub(super) fn inhibition(&self) -> (bool, Option<Duration>) {
        let now = SystemTime::now();
        self.inhibition_at(now).display(now)
    }

    pub(super) fn new(commands: Sender<NotificationCommand>) -> Self {
        Self {
            commands,
            presenter: None,
            inhibition: Rc::new(Cell::new(Inhibition::Off)),
        }
    }

    fn presenter(&mut self, state: &Entity<ShellState>, cx: &mut App) -> &Entity<Presenter> {
        self.presenter.get_or_insert_with(|| {
            cx.new(|cx| {
                Presenter::new(
                    state.clone(),
                    self.commands.clone(),
                    self.inhibition.clone(),
                    cx,
                )
            })
        })
    }

    pub(super) fn event(
        &mut self,
        event: NotificationEvent,
        outputs: &[(String, DisplayId)],
        config: &NotificationConfig,
        state: &Entity<ShellState>,
        cx: &mut App,
    ) {
        let outputs = if self.inhibition().0 { &[] } else { outputs };
        self.presenter(state, cx).update(cx, |p, cx| {
            p.config.notifications.clone_from(config);
            state.update(cx, |model, cx| {
                if p.deliveries.event(
                    event,
                    outputs,
                    config,
                    &mut model.notifications,
                    &p.commands,
                ) {
                    cx.notify();
                }
            });
            p.refresh(cx);
        });
    }

    /// Routes belong to the delivery; a newly connected output must not replay
    /// its history. Opening search embeds the current pill on that output.
    pub(super) fn sync(
        &mut self,
        config: &AppConfig,
        outputs: &[(String, DisplayId, bool)],
        model: &Entity<ShellState>,
        cx: &mut App,
    ) {
        self.presenter(model, cx).update(cx, |p, cx| {
            // Hyprland also sends snapshots on workspace and title changes.
            // Refresh only if the output or launcher routing actually changed.
            if p.outputs.as_ref().is_some_and(|old| {
                old.len() == outputs.len()
                    && outputs.iter().all(|(name, id, search)| {
                        old.get(id).is_some_and(|(n, s)| n == name && s == search)
                    })
            }) {
                return;
            }
            p.config.clone_from(config);
            p.outputs = Some(
                outputs
                    .iter()
                    .map(|(name, id, search)| (*id, (name.clone(), *search)))
                    .collect(),
            );
            p.refresh(cx);
        });
    }

    pub(super) fn reload(&mut self, config: &AppConfig, model: &Entity<ShellState>, cx: &mut App) {
        self.presenter(model, cx).update(cx, |p, cx| {
            p.config.clone_from(config);
            model.update(cx, |model, cx| {
                if p.deliveries
                    .reload(&config.notifications, &mut model.notifications, &p.commands)
                {
                    cx.notify();
                }
            });
            p.refresh(cx);
        });
    }

    /// History controls send the identity captured by the rendered row. The
    /// worker validates actions and owns the atomic close after a nonresident action.
    pub(super) fn command(&self, command: NotificationCommand) {
        send(&self.commands, command);
    }

    /// GTK's `(notification_queued, notification_toasts)` for this connector.
    pub(super) fn output_counts(&self, connector: &str, cx: &App) -> (usize, usize) {
        self.presenter.as_ref().map_or((0, 0), |presenter| {
            let p = presenter.read(cx);
            p.deliveries
                .output_counts(connector, p.config.notifications.position)
        })
    }

    fn inhibition_at(&self, now: SystemTime) -> Inhibition {
        if matches!(self.inhibition.get(), Inhibition::Until(deadline) if deadline <= now) {
            self.inhibition.set(Inhibition::Off);
        }
        self.inhibition.get()
    }

    pub(super) fn inhibit(&mut self, duration_ms: Option<u64>, cx: &mut App) -> Result<String> {
        let now = SystemTime::now();
        let (inhibition, message) = if let Some(ms) = duration_ms.filter(|ms| *ms > 0) {
            let deadline = now
                .checked_add(Duration::from_millis(ms))
                .context("notification inhibition duration is too large")?;
            let (unit, divisor) = [
                ("d", 86_400_000),
                ("h", 3_600_000),
                ("m", 60_000),
                ("s", 1000),
            ]
            .into_iter()
            .find(|(_, divisor)| ms.is_multiple_of(*divisor))
            .unwrap_or(("ms", 1));
            (
                Inhibition::Until(deadline),
                format!("notifications inhibited for {}{unit}", ms / divisor),
            )
        } else if duration_ms.is_none() && self.inhibition_at(now) == Inhibition::Off {
            (Inhibition::Indefinite, "notifications inhibited".into())
        } else {
            (Inhibition::Off, "notifications enabled".into())
        };
        self.inhibition.set(inhibition);
        if let Some(p) = &self.presenter {
            p.update(cx, |p, cx| p.tick_inhibition(cx));
        }
        Ok(message)
    }

    pub(super) fn status(&self) -> Value {
        let now = SystemTime::now();
        let ms = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let (mode, until, remaining) = match self.inhibition_at(now) {
            Inhibition::Off => ("off", None, None),
            Inhibition::Indefinite => ("indefinite", None, None),
            Inhibition::Until(t) => (
                "timed",
                t.duration_since(UNIX_EPOCH).ok().map(ms),
                t.duration_since(now).ok().map(ms),
            ),
        };
        json!({"active": mode != "off", "mode": mode, "until_unix_ms": until, "remaining_ms": remaining})
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Inhibition {
    Off,
    Indefinite,
    Until(SystemTime),
}

impl Inhibition {
    fn display(self, now: SystemTime) -> (bool, Option<Duration>) {
        let remaining = match self {
            Self::Until(until) if until > now => until.duration_since(now).ok(),
            _ => None,
        };
        (self == Self::Indefinite || remaining.is_some(), remaining)
    }
}

#[test]
fn countdown_does_not_claim_an_expired_inhibition() {
    let deadline = UNIX_EPOCH + Duration::from_secs(10);
    let timed = Inhibition::Until(deadline);
    assert_eq!(
        timed.display(UNIX_EPOCH),
        (true, Some(Duration::from_secs(10)))
    );
    assert_eq!(timed.display(deadline), (false, None));
    assert_eq!(Inhibition::Indefinite.display(deadline), (true, None));
}

struct Presenter {
    model: Entity<ShellState>,
    commands: Sender<NotificationCommand>,
    config: AppConfig,
    outputs: Option<HashMap<DisplayId, (String, bool)>>,
    deliveries: Deliveries,
    windows: HashMap<DisplayId, WindowHandle<ToastStack>>,
    fullscreen: HashMap<String, bool>,
    colors: Colors,
    inhibition: Rc<Cell<Inhibition>>,
    next_tick: Option<Instant>,
    alarm: Alarm,
    _subscriptions: [Subscription; 2],
}

impl Presenter {
    fn new(
        model: Entity<ShellState>,
        commands: Sender<NotificationCommand>,
        inhibition: Rc<Cell<Inhibition>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.weak_entity();
        cx.set_global(Presentation {
            presenter: weak.clone(),
            pills: HashMap::new(),
            inhibition: inhibition.clone(),
        });
        let displays = cx.observe_displays(move |_, cx| {
            let _ = weak.update(cx, |p, cx| p.refresh(cx));
        });
        cx.on_release(|p, cx| {
            for handle in p.windows.values() {
                let _ = handle.update(cx, |_, w, _| w.remove_window());
            }
            if cx
                .try_global::<Presentation>()
                .is_some_and(|active| active.presenter.upgrade().is_none())
            {
                cx.remove_global::<Presentation>();
                cx.notify(p.model.entity_id());
            }
        })
        .detach();
        let model_changes = cx.observe(&model, |p, model, cx| {
            if p.fullscreen.is_empty() {
                return;
            }
            let state = model.read(cx);
            if Colors::from(super::styles::palette(cx)) != p.colors
                || p.fullscreen.iter().any(|(name, previous)| {
                    state.hyprland.monitor(name).is_some_and(|m| m.fullscreen) != *previous
                })
            {
                p.refresh(cx);
            }
        });
        let (alarm, elapsed) = Alarm::new();
        cx.spawn(async move |this, cx| {
            while elapsed.recv().await.is_ok() {
                if this
                    .update(cx, |p, cx| {
                        let now = Instant::now();
                        if p.deliveries.next_deadline().is_some_and(|t| t <= now) {
                            p.deliveries.expire_due(now, &p.commands);
                            p.refresh(cx);
                        }
                        if p.next_tick.is_some_and(|t| t <= now) {
                            p.tick_inhibition(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let colors = Colors::from(super::styles::palette(cx));
        let mut presenter = Self {
            model,
            commands,
            config: AppConfig::default(),
            outputs: None,
            deliveries: Deliveries::default(),
            windows: HashMap::new(),
            fullscreen: HashMap::new(),
            colors,
            inhibition,
            next_tick: None,
            alarm,
            _subscriptions: [displays, model_changes],
        };
        if presenter.inhibition.get() != Inhibition::Off {
            presenter.tick_inhibition(cx);
        }
        presenter
    }

    fn arm(&self) {
        self.alarm.set(
            self.deliveries
                .next_deadline()
                .into_iter()
                .chain(self.next_tick)
                .min(),
        );
    }

    fn tick_inhibition(&mut self, cx: &mut App) {
        self.next_tick = if let Inhibition::Until(until) = self.inhibition.get() {
            let remaining = until.duration_since(SystemTime::now()).unwrap_or_default();
            if remaining.is_zero() {
                self.inhibition.set(Inhibition::Off);
                None
            } else {
                Some(Instant::now() + remaining.min(Duration::from_secs(1)))
            }
        } else {
            None
        };
        self.arm();
        cx.notify(self.model.entity_id());
    }

    fn refresh(&mut self, cx: &mut App) {
        let displays: HashMap<_, _> = cx
            .displays()
            .into_iter()
            .map(|d| (d.id(), d.bounds()))
            .collect();
        self.deliveries.retain_outputs(|name, id| {
            displays.contains_key(&id)
                && self.outputs.as_ref().is_none_or(|outputs| {
                    outputs
                        .get(&id)
                        .is_some_and(|(connector, _)| connector == name)
                })
        });
        let config = &self.config.notifications;
        let now = Instant::now();
        let stacks = self.deliveries.stacks(config.position, now);
        let mut pills = HashMap::new();
        let mut surfaces = Surfaces::new();
        let mut old = std::mem::take(&mut self.windows);
        self.colors = Colors::from(super::styles::palette(cx));
        self.fullscreen.clear();
        for (id, (name, mut rows)) in stacks {
            let bounds = displays[&id];
            let fullscreen = self
                .model
                .read(cx)
                .hyprland
                .monitor(&name)
                .is_some_and(|m| m.fullscreen);
            self.fullscreen.insert(name.clone(), fullscreen);
            let style = Style::new(&self.config, &name, bounds.size.width, self.colors);
            let overlay;
            if config.position == NotificationPosition::Pill {
                let search_open = self
                    .outputs
                    .as_ref()
                    .and_then(|outputs| outputs.get(&id))
                    .is_some_and(|(_, search)| *search);
                let n = &rows[0];
                let current = cx.global::<Presentation>().pills.get(&name);
                // Choose once per output and current revision. Only search demotes it.
                overlay = !search_open
                    && current
                        .filter(|p| p.display == id && p.notice.identity() == n.identity())
                        .map_or_else(
                            || config.overlay_applies(n.urgency, fullscreen),
                            |p| p.overlay,
                        );
                pills.insert(
                    name.clone(),
                    PillNotice {
                        display: id,
                        notice: n.clone(),
                        style,
                        overlay,
                    },
                );
                if !overlay {
                    surfaces.insert((id, n.revision), Surface::Island);
                    continue;
                }
            } else {
                let eligible = |n: &Rc<Notification>| config.overlay_applies(n.urgency, fullscreen);
                overlay = rows.iter().any(eligible);
                if overlay {
                    rows.retain(eligible);
                }
            }
            let stack =
                ToastStack::new(id, rows.clone(), &self.config, bounds.size, style, overlay);
            match stack.present(old.remove(&id), bounds, cx) {
                Ok(handle) => {
                    for n in rows {
                        surfaces.insert((id, n.revision), Surface::Popup(handle.window_id()));
                    }
                    self.windows.insert(id, handle);
                }
                Err(error) => {
                    log::warn!("cannot present notification on {name}: {error:#}");
                    if let Some(pill) = pills.get_mut(&name) {
                        pill.overlay = false;
                        surfaces.insert((id, pill.notice.revision), Surface::Island);
                    }
                }
            }
        }
        for handle in old.into_values() {
            let _ = handle.update(cx, |_, w, _| w.remove_window());
        }
        self.deliveries.set_surfaces(&surfaces, now);
        self.arm();
        if pills != cx.global::<Presentation>().pills {
            cx.global_mut::<Presentation>().pills = pills;
            cx.notify(self.model.entity_id());
        }
    }
}

/// GPUI's Wayland dispatcher keeps each scheduled timer until its original
/// deadline. One replaceable wait avoids accumulating timers on rapid replaces.
struct Alarm {
    deadline: Arc<Mutex<Option<Instant>>>,
    changed: mpsc::SyncSender<()>,
}

impl Alarm {
    fn new() -> (Self, Receiver<()>) {
        let deadline = Arc::new(Mutex::new(None::<Instant>));
        let next = deadline.clone();
        let (changed, resets) = mpsc::sync_channel(1);
        let (wake, elapsed) = async_channel::bounded(1);
        thread::spawn(move || {
            loop {
                let when = *next.lock().unwrap();
                if let Some(when) = when {
                    match resets.recv_timeout(when.saturating_duration_since(Instant::now())) {
                        Ok(()) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let _ = wake.try_send(());
                        }
                    }
                }
                if resets.recv().is_err() {
                    break;
                }
            }
        });
        (Self { deadline, changed }, elapsed)
    }

    fn set(&self, next: Option<Instant>) {
        let mut current = self.deadline.lock().unwrap();
        if *current != next {
            *current = next;
            let _ = self.changed.try_send(());
        }
    }
}
