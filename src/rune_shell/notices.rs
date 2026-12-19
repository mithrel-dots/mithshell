//! Presentation for the existing notification worker: toasts, the island's
//! notification pill and inhibition. No bus connection is opened here,
//! including when running the shell in isolation.
mod deliveries;
mod toast;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use async_channel::Sender;
use rune::DisplayId;
use serde_json::{Value, json};

use super::{
    outputs::Output,
    ui::{self, Subscription, Task},
};
use crate::{
    config::{AppConfig, NotificationConfig, NotificationPosition},
    notifications::{NotificationCommand, NotificationEvent},
    state::{HyprlandSnapshot, Notification, NotificationIdentity},
};
use deliveries::{Deliveries, Surface, Surfaces, send};
use toast::Popup;

/// A notification shown as the island's own face, or above a fullscreen window.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PillNotice {
    notice: Rc<Notification>,
    display: DisplayId,
    pub overlay: bool,
}

thread_local! {
    // Views read these while an event or a frame borrows the shell.
    static PILLS: RefCell<HashMap<String, PillNotice>> = RefCell::default();
    static INHIBITION: Cell<Inhibition> = const { Cell::new(Inhibition::Off) };
}

/// The pill shown on an output. A change notifies the model's observers.
pub(super) fn pill(connector: &str) -> Option<PillNotice> {
    PILLS.with_borrow(|pills| pills.get(connector).cloned())
}

/// Whether notifications are inhibited and for how long, unless there is nothing to show.
pub(super) fn displayed_inhibition() -> Option<(bool, Option<Duration>)> {
    Some(INHIBITION.get().display(SystemTime::now()))
}

fn hover(display: DisplayId, target: NotificationIdentity, surface: Surface, entered: bool) {
    ui::defer(move |shell, _| {
        let notices = &mut shell.notices;
        if notices
            .deliveries
            .hover(&display, target, surface, entered, Instant::now())
        {
            notices.arm();
        }
    });
}

pub(super) struct Notices {
    commands: Sender<NotificationCommand>,
    config: AppConfig,
    /// The outputs with an island, and whether a launcher is open there.
    outputs: HashMap<DisplayId, (String, Output, bool)>,
    deliveries: Deliveries,
    popups: HashMap<DisplayId, Popup>,
    next_popup: u64,
    /// Whether each output with notifications had a fullscreen window when they were placed.
    fullscreen: Rc<RefCell<HashMap<String, bool>>>,
    next_tick: Option<Instant>,
    alarm: Option<(Instant, Task)>,
    _model: Subscription,
}

impl Notices {
    pub fn new(commands: Sender<NotificationCommand>) -> Self {
        let fullscreen = Rc::<RefCell<HashMap<String, bool>>>::default();
        let placed = fullscreen.clone();
        let model = ui::model();
        let subscription = model.observe(move || {
            let model = ui::model();
            let hyprland = &model.read().hyprland;
            let moved = placed
                .borrow()
                .iter()
                .any(|(name, previous)| is_fullscreen(hyprland, name) != *previous);
            if moved {
                ui::defer(|shell, _| shell.notices.refresh(false));
            }
        });
        Self {
            commands,
            config: AppConfig::default(),
            outputs: HashMap::new(),
            deliveries: Deliveries::default(),
            popups: HashMap::new(),
            next_popup: 0,
            fullscreen,
            next_tick: None,
            alarm: None,
            _model: subscription,
        }
    }

    pub fn event(
        &mut self,
        event: NotificationEvent,
        outputs: &[(String, Output)],
        config: &NotificationConfig,
    ) {
        let inhibited = inhibition_at(SystemTime::now()) != Inhibition::Off;
        let outputs: Vec<_> = outputs
            .iter()
            .filter(|_| !inhibited)
            .map(|(name, output)| (name.clone(), output.id.clone()))
            .collect();
        self.config.notifications.clone_from(config);
        let changed = ui::model().update_quietly(|model| {
            self.deliveries.event(
                event,
                &outputs,
                config,
                &mut model.notifications,
                &self.commands,
            )
        });
        self.refresh(changed);
    }

    /// Routes belong to the delivery; a newly connected output must not replay
    /// its history. Opening search embeds the current pill on that output.
    pub fn sync(&mut self, config: &AppConfig, outputs: &[(String, Output, bool)]) {
        // Hyprland also sends snapshots on workspace and title changes.
        // Refresh only if an output or the launcher routing actually changed.
        if self.outputs.len() == outputs.len()
            && outputs
                .iter()
                .all(|entry| self.outputs.get(&entry.1.id) == Some(entry))
        {
            return;
        }
        self.config.clone_from(config);
        self.outputs = outputs
            .iter()
            .map(|entry| (entry.1.id.clone(), entry.clone()))
            .collect();
        self.refresh(false);
    }

    pub fn reload(&mut self, config: &AppConfig) {
        self.config.clone_from(config);
        let changed = ui::model().update_quietly(|model| {
            self.deliveries.reload(
                &config.notifications,
                &mut model.notifications,
                &self.commands,
            )
        });
        self.refresh(changed);
    }

    /// History controls send the identity captured by the rendered row. The
    /// worker validates actions and owns the atomic close after a nonresident action.
    pub fn command(&self, command: NotificationCommand) {
        send(&self.commands, command);
    }

    /// Queued and shown notifications of an output.
    pub fn output_counts(&self, connector: &str) -> (usize, usize) {
        self.deliveries
            .output_counts(connector, self.config.notifications.position)
    }

    pub fn inhibit(&mut self, duration_ms: Option<u64>) -> Result<String> {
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
        } else if duration_ms.is_none() && inhibition_at(now) == Inhibition::Off {
            (Inhibition::Indefinite, "notifications inhibited".into())
        } else {
            (Inhibition::Off, "notifications enabled".into())
        };
        INHIBITION.set(inhibition);
        self.tick_inhibition();
        Ok(message)
    }

    pub fn status(&self) -> Value {
        let now = SystemTime::now();
        let ms = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let (mode, until, remaining) = match inhibition_at(now) {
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

    fn arm(&mut self) {
        let next = self
            .deliveries
            .next_deadline()
            .into_iter()
            .chain(self.next_tick)
            .min();
        if self.alarm.as_ref().map(|(at, _)| *at) != next {
            self.alarm = next.map(|at| {
                let delay = at.saturating_duration_since(Instant::now());
                (at, ui::after(delay, |shell, _| shell.notices.elapsed()))
            });
        }
    }

    fn elapsed(&mut self) {
        self.alarm = None;
        let now = Instant::now();
        if self.deliveries.next_deadline().is_some_and(|t| t <= now) {
            self.deliveries.expire_due(now, &self.commands);
            self.refresh(false);
        }
        if self.next_tick.is_some_and(|t| t <= now) {
            self.tick_inhibition();
        }
        self.arm();
    }

    fn tick_inhibition(&mut self) {
        self.next_tick = match INHIBITION.get() {
            Inhibition::Until(until) => {
                let remaining = until.duration_since(SystemTime::now()).unwrap_or_default();
                if remaining.is_zero() {
                    INHIBITION.set(Inhibition::Off);
                    None
                } else {
                    Some(Instant::now() + remaining.min(Duration::from_secs(1)))
                }
            }
            _ => None,
        };
        self.arm();
        ui::model().notify();
    }

    /// Place every delivery. `changed` says that the model's history did, too.
    fn refresh(&mut self, changed: bool) {
        self.deliveries.retain_outputs(|name, id| {
            self.outputs
                .get(id)
                .is_some_and(|(connector, ..)| connector == name)
        });
        let config = &self.config.notifications;
        let now = Instant::now();
        let model = ui::model();
        let mut pills = HashMap::new();
        let mut surfaces = Surfaces::new();
        let mut old = std::mem::take(&mut self.popups);
        self.fullscreen.borrow_mut().clear();
        for (id, (name, mut rows)) in self.deliveries.stacks(config.position, now) {
            let (_, output, search_open) = &self.outputs[&id];
            let fullscreen = is_fullscreen(&model.read().hyprland, &name);
            self.fullscreen
                .borrow_mut()
                .insert(name.clone(), fullscreen);
            let previous = old.remove(&id);
            let overlay;
            if config.position == NotificationPosition::Pill {
                let n = &rows[0];
                // Choose once per output and current revision. Only search demotes it.
                overlay = !search_open
                    && pill(&name)
                        .filter(|p| p.display == id && p.notice.identity() == n.identity())
                        .map_or_else(
                            || config.overlay_applies(n.urgency, fullscreen),
                            |p| p.overlay,
                        );
                pills.insert(
                    name.clone(),
                    PillNotice {
                        display: id.clone(),
                        notice: n.clone(),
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
            let popup = Popup::present(
                previous,
                || {
                    self.next_popup += 1;
                    self.next_popup
                },
                &id,
                &rows,
                &self.config,
                (&name, output.size),
                overlay,
            );
            for n in rows {
                surfaces.insert((id.clone(), n.revision), Surface::Popup(popup.id));
            }
            self.popups.insert(id, popup);
        }
        // The rest leave, unless their output is gone or the session locks.
        for (id, popup) in old {
            if self.outputs.contains_key(&id) {
                popup.clear(&self.config);
                self.popups.insert(id, popup);
            }
        }
        self.retire();
        self.deliveries.set_surfaces(&surfaces, now);
        self.arm();
        if PILLS.with_borrow(|current| *current != pills) {
            PILLS.set(pills);
            model.notify();
        } else if changed {
            model.notify();
        }
    }

    /// Close popups whose last notification has left.
    fn retire(&mut self) {
        self.popups.retain(|_, popup| !popup.is_empty());
    }
}

fn is_fullscreen(hyprland: &HyprlandSnapshot, monitor: &str) -> bool {
    hyprland.monitor(monitor).is_some_and(|m| m.fullscreen)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

/// The current inhibition, which ends by itself.
fn inhibition_at(now: SystemTime) -> Inhibition {
    if matches!(INHIBITION.get(), Inhibition::Until(deadline) if deadline <= now) {
        INHIBITION.set(Inhibition::Off);
    }
    INHIBITION.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::NotificationOverlay,
        rune_shell::ShellState,
        state::{HyprlandMonitor, NotificationTimeout, Urgency},
    };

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

    fn state() -> ShellState {
        ShellState {
            locked: false,
            hyprland: Default::default(),
            system: Default::default(),
            media: None,
            media_observed_at: Instant::now(),
            visualizer: Default::default(),
            weather: None,
            weather_failed: false,
            palette: crate::theme::generate(&Default::default()).unwrap(),
            phones: vec![],
            steam_controllers: vec![],
            tray: vec![],
            notifications: vec![],
            audio_mutation: async_channel::unbounded().0,
            pending_volume: Default::default(),
            tarragon_connected: false,
        }
    }

    fn show(id: u32) -> NotificationEvent {
        NotificationEvent::Show(Notification {
            id,
            revision: id.into(),
            app_name: "test".into(),
            app_icon: None,
            summary: format!("notice {id}"),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: false,
            transient: false,
            timeout: NotificationTimeout::Never,
            actions: vec![],
            received_at_unix_seconds: 0,
        })
    }

    #[test]
    fn inhibited_or_locked_outputs_show_nothing_but_keep_the_history() {
        let model = ui::Model::install(state());
        let (commands, _worker) = async_channel::unbounded();
        let mut notices = Notices::new(commands);
        let config = AppConfig::default();
        let output = Output {
            id: DisplayId::from_raw(1),
            size: (1920., 1080.),
        };
        let route = [("DP-1".to_owned(), output.clone())];
        let shown = || pill("DP-1").map(|pill| pill.notice.id);
        let notified = Rc::new(Cell::new(0));
        let count = notified.clone();
        let _observer = model.observe(move || count.set(count.get() + 1));

        notices.sync(&config, &[("DP-1".into(), output, false)]);
        assert_eq!((shown(), notified.get()), (None, 0));
        notices.event(show(1), &route, &config.notifications);
        notices.event(show(2), &route, &config.notifications);
        assert_eq!((shown(), notified.get()), (Some(1), 2));
        assert_eq!(notices.output_counts("DP-1"), (1, 0));

        assert_eq!(
            notices.inhibit(Some(300_000)).unwrap(),
            "notifications inhibited for 5m"
        );
        assert!(displayed_inhibition().unwrap().0);
        assert_eq!(notices.status()["mode"], "timed");
        notices.event(show(3), &route, &config.notifications);
        assert_eq!(notices.output_counts("DP-1"), (1, 0));
        assert_eq!(notices.inhibit(None).unwrap(), "notifications enabled");
        assert_eq!(displayed_inhibition(), Some((false, None)));

        // The lock takes every output away. They come back without a replay.
        let output = notices.outputs[&DisplayId::from_raw(1)].clone();
        notices.sync(&config, &[]);
        assert_eq!(shown(), None);
        notices.sync(&config, &[output]);
        assert_eq!(shown(), None);
        assert_eq!(model.read().notifications.len(), 3);
    }

    #[test]
    fn search_embeds_a_pill_that_belongs_above_fullscreen_and_closing_it_does_not_raise_it() {
        let mut state = state();
        state.hyprland.monitors.push(HyprlandMonitor {
            name: "DP-1".into(),
            id: 0,
            focused: true,
            active_workspace: Default::default(),
            special_workspace: Default::default(),
            reserved: [0; 4],
            fullscreen: true,
        });
        ui::Model::install(state);
        let (commands, _worker) = async_channel::unbounded();
        let mut notices = Notices::new(commands);
        let mut config = AppConfig::default();
        config.notifications.overlay_over_fullscreen = NotificationOverlay::Normal;
        let output = Output {
            id: DisplayId::from_raw(1),
            size: (1920., 1080.),
        };
        let route = [("DP-1".to_owned(), output.clone())];
        for search_open in [true, false] {
            notices.sync(&config, &[("DP-1".into(), output.clone(), search_open)]);
            if search_open {
                notices.event(show(1), &route, &config.notifications);
            }
            assert!(!pill("DP-1").unwrap().overlay);
        }
    }
}
