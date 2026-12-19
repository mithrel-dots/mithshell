use std::{
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use async_channel::Sender;
use rune::DisplayId;

use crate::{
    config::{NotificationConfig, NotificationPosition},
    notifications::{CloseReason, NotificationCommand, NotificationEvent},
    state::{Notification, NotificationIdentity},
};

struct Popup {
    notice: Rc<Notification>,
    outputs: Vec<Output>,
    remaining: Option<Duration>,
    deadline: Option<Instant>,
}

impl Popup {
    fn resume(&mut self, now: Instant) {
        if self.deadline.is_none() && !self.outputs.iter().any(|o| o.hovered) {
            self.deadline = self.remaining.and_then(|delay| now.checked_add(delay));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    Island,
    /// A toast stack or fullscreen pill, by a number no other surface had.
    Popup(u64),
}

struct Output {
    name: String,
    display: DisplayId,
    // A replacement keeps its queue slot only on outputs that already had it.
    order: u64,
    surface: Option<Surface>,
    hovered: bool,
}

/// Oldest delivery first. A retained notification only needs a popup record
/// until it hides; its actionable history lives in ShellState.
#[derive(Default)]
pub(super) struct Deliveries {
    popups: Vec<Popup>,
}

pub(super) type Stacks = HashMap<DisplayId, (String, Vec<Rc<Notification>>)>;
pub(super) type Surfaces = HashMap<(DisplayId, u64), Surface>;

impl Deliveries {
    /// Returns whether the dashboard history changed.
    pub(super) fn event(
        &mut self,
        event: NotificationEvent,
        outputs: &[(String, DisplayId)],
        config: &NotificationConfig,
        history: &mut Vec<Notification>,
        commands: &Sender<NotificationCommand>,
    ) -> bool {
        let notice = match event {
            NotificationEvent::Closed { target, .. } => {
                self.popups.retain(|p| p.notice.identity() != target);
                let count = history.len();
                history.retain(|n| n.identity() != target);
                return count != history.len();
            }
            NotificationEvent::Show(notice) => notice,
        };

        let target = notice.identity();
        let previous = self
            .popups
            .iter()
            .position(|p| p.notice.id == target.id)
            .map(|index| self.popups.remove(index));
        let count = history.len();
        history.retain(|n| n.id != target.id);
        let mut changed = history.len() != count;
        if !config.enabled {
            close(commands, target, CloseReason::Expired);
            return changed;
        }

        let capacity = config.max_history.max(1);
        if !notice.transient {
            history.insert(0, notice.clone());
            changed = true;
        }
        changed |= self.trim_history(capacity, history, commands);

        if !outputs.is_empty() || notice.transient {
            let pill = config.position == NotificationPosition::Pill;
            // A persistent displayed pill must still advance its queue. A
            // suppressed persistent transient has no such presentation timeout.
            let timeout = notice
                .timeout
                .resolve(config.timeout_ms)
                .or_else(|| (pill && !outputs.is_empty()).then_some(config.timeout_ms));
            let destinations = outputs
                .iter()
                .map(|(name, display)| {
                    let existing = previous.as_ref().and_then(|p| {
                        p.outputs
                            .iter()
                            .find(|o| o.display == *display && o.name == *name)
                    });
                    Output {
                        name: name.clone(),
                        display: display.clone(),
                        order: existing
                            .filter(|_| pill)
                            .map_or(target.revision, |o| o.order),
                        surface: None,
                        hovered: false,
                    }
                })
                .collect();
            self.popups.push(Popup {
                remaining: timeout.map(Duration::from_millis),
                deadline: None,
                notice: Rc::new(notice),
                outputs: destinations,
            });

            // Never-expiring transients, including ones with no output, have
            // their own budget and cannot evict a retained delivery.
            let transients: Vec<_> = self
                .popups
                .iter()
                .filter(|p| p.notice.transient)
                .map(|p| p.notice.identity())
                .collect();
            for &old in &transients[..transients.len().saturating_sub(capacity)] {
                self.expire(old, commands);
            }

            for (_, display) in outputs {
                let queue = self.queue(display);
                // A pill keeps the current item plus the most recent backlog.
                let (start, limit) = if pill {
                    (1, capacity.saturating_add(1))
                } else {
                    (0, config.max_visible.max(1))
                };
                for (_, old) in queue
                    .iter()
                    .skip(start)
                    .take(queue.len().saturating_sub(limit))
                {
                    self.expire(old.identity(), commands);
                }
            }
        }
        changed
    }

    pub(super) fn reload(
        &mut self,
        config: &NotificationConfig,
        history: &mut Vec<Notification>,
        commands: &Sender<NotificationCommand>,
    ) -> bool {
        for p in self.popups.drain(..).filter(|p| p.notice.transient) {
            close(commands, p.notice.identity(), CloseReason::Dismissed);
        }
        self.trim_history(config.max_history.max(1), history, commands)
    }

    fn trim_history(
        &mut self,
        capacity: usize,
        history: &mut Vec<Notification>,
        commands: &Sender<NotificationCommand>,
    ) -> bool {
        if history.len() <= capacity {
            return false;
        }
        for n in history.drain(capacity..) {
            self.popups.retain(|p| p.notice.identity() != n.identity());
            close(commands, n.identity(), CloseReason::Dismissed);
        }
        true
    }

    fn expire(&mut self, target: NotificationIdentity, commands: &Sender<NotificationCommand>) {
        let Some(i) = self
            .popups
            .iter()
            .position(|p| p.notice.identity() == target)
        else {
            return;
        };
        let popup = self.popups.remove(i);
        if popup.notice.transient {
            close(commands, target, CloseReason::Expired);
        }
    }

    pub(super) fn expire_due(&mut self, now: Instant, commands: &Sender<NotificationCommand>) {
        self.popups.retain(|p| {
            let expired = p.deadline.is_some_and(|deadline| deadline <= now);
            if expired && p.notice.transient {
                close(commands, p.notice.identity(), CloseReason::Expired);
            }
            !expired
        });
    }

    pub(super) fn retain_outputs(&mut self, connected: impl Fn(&str, &DisplayId) -> bool) {
        for p in &mut self.popups {
            p.outputs.retain(|o| connected(&o.name, &o.display));
        }
        self.popups
            .retain(|p| p.notice.transient || !p.outputs.is_empty());
    }

    pub(super) fn output_counts(
        &self,
        connector: &str,
        position: NotificationPosition,
    ) -> (usize, usize) {
        let entries = self
            .popups
            .iter()
            .filter(|p| p.outputs.iter().any(|o| o.name == connector))
            .count();
        if position == NotificationPosition::Pill {
            (entries.saturating_sub(1), 0)
        } else {
            // Fullscreen filtering hides rows without retiring their toast entries.
            (0, entries)
        }
    }

    fn queue(&self, display: &DisplayId) -> Vec<(u64, Rc<Notification>)> {
        let mut rows: Vec<_> = self
            .popups
            .iter()
            .filter_map(|p| {
                let output = p.outputs.iter().find(|o| o.display == *display)?;
                Some((output.order, p.notice.clone()))
            })
            .collect();
        rows.sort_unstable_by_key(|(order, _)| *order);
        rows
    }

    pub(super) fn stacks(&mut self, position: NotificationPosition, now: Instant) -> Stacks {
        let mut stacks = Stacks::new();
        for p in &self.popups {
            for o in &p.outputs {
                stacks
                    .entry(o.display.clone())
                    .or_insert_with(|| (o.name.clone(), Vec::new()));
            }
        }
        let mut visible = std::collections::HashSet::new();
        for (display, (_, rows)) in &mut stacks {
            let mut queue = self.queue(display);
            if position == NotificationPosition::Pill {
                queue.truncate(1);
            } else {
                queue.reverse();
            }
            for (_, n) in queue {
                visible.insert(n.revision);
                rows.push(n);
            }
        }
        for p in &mut self.popups {
            if p.outputs.is_empty() || visible.contains(&p.notice.revision) {
                p.resume(now);
            } else {
                // The only output already showing a mirrored pill can unplug
                // while another output still has the same delivery queued.
                p.deadline = None;
            }
        }
        stacks
    }

    /// A hidden row or a destroyed surface will not receive a pointer leave.
    pub(super) fn set_surfaces(&mut self, surfaces: &Surfaces, now: Instant) {
        for p in &mut self.popups {
            let mut released = false;
            for o in &mut p.outputs {
                let surface = surfaces
                    .get(&(o.display.clone(), p.notice.revision))
                    .copied();
                if o.surface != surface {
                    released |= o.hovered;
                    o.hovered = false;
                    o.surface = surface;
                }
            }
            if released {
                p.resume(now);
            }
        }
    }

    pub(super) fn hover(
        &mut self,
        display: &DisplayId,
        target: NotificationIdentity,
        surface: Surface,
        entered: bool,
        now: Instant,
    ) -> bool {
        let Some(p) = self
            .popups
            .iter_mut()
            .find(|p| p.notice.identity() == target)
        else {
            return false;
        };
        let Some(o) = p
            .outputs
            .iter_mut()
            .find(|o| o.display == *display && o.surface == Some(surface))
        else {
            return false;
        };
        if o.hovered == entered || p.deadline.is_some_and(|t| t <= now) {
            return false;
        }
        o.hovered = entered;
        if entered {
            if let Some(deadline) = p.deadline.take() {
                p.remaining = Some(deadline.saturating_duration_since(now));
            }
        } else {
            p.resume(now);
        }
        true
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.popups.iter().filter_map(|p| p.deadline).min()
    }
}

pub(super) fn send(commands: &Sender<NotificationCommand>, command: NotificationCommand) {
    if let Err(error) = commands.try_send(command) {
        log::warn!("cannot send notification command: {error}");
    }
}

fn close(
    commands: &Sender<NotificationCommand>,
    target: NotificationIdentity,
    reason: CloseReason,
) {
    send(commands, NotificationCommand::Close { target, reason });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{NotificationAction, NotificationTimeout, Urgency};

    fn notice(
        id: u32,
        revision: u64,
        transient: bool,
        timeout: NotificationTimeout,
    ) -> Notification {
        Notification {
            id,
            revision,
            app_name: "test".into(),
            app_icon: None,
            summary: format!("notice {revision}"),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: true,
            transient,
            timeout,
            actions: vec![NotificationAction {
                key: "reply".into(),
                label: "Reply".into(),
            }],
            received_at_unix_seconds: 0,
        }
    }

    #[test]
    fn replacement_moves_outputs_and_survives_old_deadline_and_close() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig::default();
        let now = Instant::now();
        let ms = Duration::from_millis;
        let a = [("A".into(), DisplayId::from_raw(1))];
        let b = [("B".into(), DisplayId::from_raw(2))];
        let old = notice(9, 101, true, NotificationTimeout::Millis(10));
        let new = notice(9, 129, true, NotificationTimeout::Millis(20));
        live.event(
            NotificationEvent::Show(old.clone()),
            &a,
            &cfg,
            &mut history,
            &tx,
        );
        live.stacks(cfg.position, now);
        live.event(
            NotificationEvent::Show(new.clone()),
            &b,
            &cfg,
            &mut history,
            &tx,
        );
        live.stacks(cfg.position, now + ms(3));
        live.event(
            NotificationEvent::Closed {
                target: old.identity(),
                reason: CloseReason::ClosedByCall,
            },
            &[],
            &cfg,
            &mut history,
            &tx,
        );
        live.expire_due(now + ms(10), &tx);
        let stacks = live.stacks(cfg.position, now + ms(10));
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[&b[0].1].1[0].identity(), new.identity());
        assert!(history.is_empty() && rx.is_empty());
        live.expire_due(now + ms(23), &tx);
        live.expire_due(now + ms(24), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Expired })
            if target == new.identity())
        );
        assert!(rx.is_empty() && live.next_deadline().is_none());
    }

    #[test]
    fn retained_history_survives_popup_expiry_and_reconciles_only_the_worker_revision() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig::default();
        let now = Instant::now();
        let shown = [("A".into(), DisplayId::from_raw(1))];
        let old = notice(7, 45, false, NotificationTimeout::Millis(10));
        live.event(
            NotificationEvent::Show(old.clone()),
            &shown,
            &cfg,
            &mut history,
            &tx,
        );
        live.stacks(cfg.position, now);
        live.expire_due(now + Duration::from_secs(1), &tx);
        assert_eq!(history, std::slice::from_ref(&old));
        assert!(live.popups.is_empty() && rx.is_empty());
        let new = notice(7, 56, false, NotificationTimeout::Never);
        live.event(
            NotificationEvent::Show(new.clone()),
            &[],
            &cfg,
            &mut history,
            &tx,
        );
        for (target, changed) in [(old.identity(), false), (new.identity(), true)] {
            assert_eq!(
                live.event(
                    NotificationEvent::Closed {
                        target,
                        reason: CloseReason::Dismissed
                    },
                    &[],
                    &cfg,
                    &mut history,
                    &tx
                ),
                changed
            );
            if !changed {
                assert_eq!(history, std::slice::from_ref(&new));
            }
        }
        assert!(history.is_empty() && rx.is_empty());
    }

    #[test]
    fn no_output_transients_expire_and_do_not_displace_retained_history() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig {
            max_history: 1,
            ..Default::default()
        };
        let now = Instant::now();
        let saved = notice(1, 1, false, NotificationTimeout::Never);
        let persistent = notice(2, 2, true, NotificationTimeout::Never);
        let timed = notice(3, 3, true, NotificationTimeout::Millis(5));
        for n in [&saved, &persistent, &timed] {
            live.event(
                NotificationEvent::Show(n.clone()),
                &[],
                &cfg,
                &mut history,
                &tx,
            );
            assert!(live.stacks(cfg.position, now).is_empty());
        }
        assert_eq!(history, std::slice::from_ref(&saved));
        assert_eq!(live.popups.len(), 1);
        live.expire_due(now + Duration::from_millis(5), &tx);
        for n in [persistent, timed] {
            assert!(
                matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Expired })
                if target == n.identity())
            );
        }
        let newer = notice(4, 4, false, NotificationTimeout::Never);
        live.event(
            NotificationEvent::Show(newer.clone()),
            &[],
            &cfg,
            &mut history,
            &tx,
        );
        assert_eq!(history, [newer]);
        assert!(
            matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Dismissed })
            if target == saved.identity())
        );
        assert!(live.popups.is_empty() && rx.is_empty());
    }

    #[test]
    fn rerouted_replacement_keeps_its_pill_slot_only_on_existing_outputs() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, _) = async_channel::unbounded();
        let cfg = NotificationConfig::default();
        let outputs = [
            ("A".into(), DisplayId::from_raw(1)),
            ("B".into(), DisplayId::from_raw(2)),
        ];
        let old = notice(1, 10, false, NotificationTimeout::Never);
        let other = notice(2, 20, false, NotificationTimeout::Never);
        let replacement = notice(1, 30, false, NotificationTimeout::Never);
        for (n, route) in [
            (old, &outputs[..1]),
            (other.clone(), &outputs[1..]),
            (replacement.clone(), &outputs[..]),
        ] {
            live.event(NotificationEvent::Show(n), route, &cfg, &mut history, &tx);
        }
        let stacks = live.stacks(cfg.position, Instant::now());
        assert_eq!(
            stacks[&outputs[0].1].1[0].identity(),
            replacement.identity()
        );
        assert_eq!(stacks[&outputs[1].1].1[0].identity(), other.identity());
    }

    #[test]
    fn mirrored_toast_overflow_hides_history_and_closes_each_transient_once() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig {
            position: NotificationPosition::TopRight,
            max_visible: 1,
            ..Default::default()
        };
        let outputs = [
            ("A".into(), DisplayId::from_raw(1)),
            ("B".into(), DisplayId::from_raw(2)),
        ];
        let retained = notice(1, 10, false, NotificationTimeout::Never);
        let transient = notice(2, 20, true, NotificationTimeout::Never);
        let newest = notice(3, 30, true, NotificationTimeout::Never);
        for n in [&retained, &transient, &newest] {
            live.event(
                NotificationEvent::Show(n.clone()),
                &outputs,
                &cfg,
                &mut history,
                &tx,
            );
        }
        let stacks = live.stacks(cfg.position, Instant::now());
        for (_, id) in outputs {
            assert_eq!(stacks[&id].1.len(), 1);
            assert_eq!(stacks[&id].1[0].identity(), newest.identity());
        }
        assert_eq!(history, [retained]);
        assert!(
            matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Expired })
            if target == transient.identity())
        );
        assert!(rx.is_empty());
    }

    #[test]
    fn queued_pill_gets_its_full_timeout_when_presented() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig {
            timeout_ms: 20,
            ..Default::default()
        };
        let now = Instant::now();
        let ms = Duration::from_millis;
        let output = [("A".into(), DisplayId::from_raw(1))];
        let first = notice(1, 10, false, NotificationTimeout::Never);
        let next = notice(2, 20, true, NotificationTimeout::Millis(5));
        for n in [&first, &next] {
            live.event(
                NotificationEvent::Show(n.clone()),
                &output,
                &cfg,
                &mut history,
                &tx,
            );
            assert_eq!(
                live.stacks(cfg.position, now)[&output[0].1].1[0].identity(),
                first.identity()
            );
        }
        assert_eq!(live.next_deadline(), Some(now + ms(20)));
        live.expire_due(now + ms(20), &tx);
        assert_eq!(
            live.stacks(cfg.position, now + ms(20))[&output[0].1].1[0].identity(),
            next.identity()
        );
        assert_eq!(live.next_deadline(), Some(now + ms(25)));
        assert!(rx.is_empty());
    }

    #[test]
    fn output_counts_exclude_current_pills_and_include_hidden_toasts() {
        use NotificationPosition::{BelowPill, Pill, TopRight};
        let outputs = [
            ("A".into(), DisplayId::from_raw(1)),
            ("B".into(), DisplayId::from_raw(2)),
        ];
        let mut critical = notice(1, 10, false, NotificationTimeout::Millis(50));
        critical.urgency = Urgency::Critical;
        let fullscreen_surfaces = Surfaces::from([
            ((outputs[0].1.clone(), critical.revision), Surface::Popup(1)),
            ((outputs[1].1.clone(), critical.revision), Surface::Popup(2)),
        ]);
        let now = Instant::now();
        let deadline = now + Duration::from_millis(50);
        for (position, three, two, one) in [
            (Pill, (2, 0), (1, 0), (0, 0)),
            (BelowPill, (0, 3), (0, 2), (0, 1)),
            (TopRight, (0, 3), (0, 2), (0, 1)),
        ] {
            let config = NotificationConfig {
                position,
                overlay_over_fullscreen: crate::config::NotificationOverlay::Critical,
                ..Default::default()
            };
            let mut live = Deliveries::default();
            let mut history = Vec::new();
            let (tx, _) = async_channel::unbounded();
            for (n, route) in [
                (critical.clone(), &outputs[..]),
                (
                    notice(2, 20, false, NotificationTimeout::Never),
                    &outputs[..1],
                ),
                (
                    notice(3, 30, false, NotificationTimeout::Never),
                    &outputs[..1],
                ),
            ] {
                live.event(
                    NotificationEvent::Show(n),
                    route,
                    &config,
                    &mut history,
                    &tx,
                );
            }
            live.stacks(position, now);
            live.set_surfaces(&fullscreen_surfaces, now);
            assert_eq!(live.output_counts("A", position), three);
            assert_eq!(live.output_counts("B", position), one);
            assert_eq!(live.next_deadline(), Some(deadline));
            live.expire_due(deadline, &tx);
            live.stacks(position, deadline);
            assert_eq!(live.output_counts("A", position), two);
            assert_eq!(live.output_counts("B", position), (0, 0));
            assert_eq!(history.len(), 3);
        }
    }

    #[test]
    fn hover_on_either_copy_freezes_only_that_revision_until_the_last_leave() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig::default();
        let a = DisplayId::from_raw(1);
        let b = DisplayId::from_raw(2);
        let outputs = [("A".into(), a.clone()), ("B".into(), b.clone())];
        let n = notice(7, 32, true, NotificationTimeout::Millis(100));
        let target = n.identity();
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        live.event(
            NotificationEvent::Show(n),
            &outputs,
            &cfg,
            &mut history,
            &tx,
        );
        live.stacks(cfg.position, now);
        let overlay = Surface::Popup(3);
        let mut surfaces = Surfaces::from([
            ((a.clone(), target.revision), Surface::Island),
            ((b.clone(), target.revision), overlay),
        ]);
        live.set_surfaces(&surfaces, now);
        live.hover(&a, target, Surface::Island, true, at(30));
        live.hover(&b, target, overlay, true, at(40));
        live.hover(&a, target, Surface::Island, false, at(90));
        live.expire_due(at(200), &tx);
        assert!(live.next_deadline().is_none() && rx.is_empty());

        // Recreating a hovered overlay never relies on its pointer-leave event.
        surfaces.insert((b.clone(), target.revision), Surface::Island);
        live.set_surfaces(&surfaces, at(200));
        live.hover(&b, target, overlay, true, at(201));
        assert_eq!(live.next_deadline(), Some(at(270)));
        let replacement = notice(target.id, 40, true, NotificationTimeout::Millis(8));
        let new = replacement.identity();
        live.event(
            NotificationEvent::Show(replacement),
            &outputs,
            &cfg,
            &mut history,
            &tx,
        );
        live.stacks(cfg.position, at(210));
        live.set_surfaces(
            &Surfaces::from([((a.clone(), new.revision), Surface::Island)]),
            at(210),
        );
        live.hover(&a, target, Surface::Island, true, at(212));
        assert_eq!(live.next_deadline(), Some(at(218)));
        live.expire_due(at(218), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Expired }) if target == new)
        );
        assert!(rx.is_empty());
    }

    #[test]
    fn unplug_releases_hover_and_does_not_replay_on_a_reused_display_id() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let cfg = NotificationConfig::default();
        let display = DisplayId::from_raw(3);
        let output = [("DP-1".into(), display.clone())];
        let transient = notice(1, 7, true, NotificationTimeout::Millis(20));
        let saved = notice(2, 9, false, NotificationTimeout::Never);
        let now = Instant::now();
        for n in [&transient, &saved] {
            live.event(
                NotificationEvent::Show(n.clone()),
                &output,
                &cfg,
                &mut history,
                &tx,
            );
        }
        live.stacks(cfg.position, now);
        live.set_surfaces(
            &Surfaces::from([((display.clone(), transient.revision), Surface::Island)]),
            now,
        );
        live.hover(
            &display,
            transient.identity(),
            Surface::Island,
            true,
            now + Duration::from_millis(5),
        );
        live.retain_outputs(|name, id| (name, id) == ("DP-2", &display));
        let reconnected = now + Duration::from_secs(1);
        assert!(live.stacks(cfg.position, reconnected).is_empty());
        let deadline = reconnected + Duration::from_millis(15);
        assert_eq!(live.next_deadline(), Some(deadline));
        live.expire_due(deadline, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Expired }) if target == transient.identity())
        );
        assert_eq!(history, [saved]);
        assert!(rx.is_empty());
    }

    #[test]
    fn reload_dismisses_transients_and_only_excess_history_even_when_disabling() {
        let mut live = Deliveries::default();
        let mut history = Vec::new();
        let (tx, rx) = async_channel::unbounded();
        let mut cfg = NotificationConfig::default();
        let output = [("A".into(), DisplayId::from_raw(3))];
        let old = notice(2, 1, false, NotificationTimeout::Never);
        let keep = notice(3, 2, false, NotificationTimeout::Never);
        let transient = notice(4, 3, true, NotificationTimeout::Never);
        for (n, route) in [(&old, &output[..]), (&keep, &output), (&transient, &[][..])] {
            live.event(
                NotificationEvent::Show(n.clone()),
                route,
                &cfg,
                &mut history,
                &tx,
            );
        }
        cfg.max_history = 1;
        cfg.enabled = false;
        assert!(live.reload(&cfg, &mut history, &tx));
        assert!(!live.reload(&cfg, &mut history, &tx));
        for expected in [transient.identity(), old.identity()] {
            assert!(
                matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Dismissed }) if target == expected)
            );
        }
        let disabled = notice(5, 4, false, NotificationTimeout::Never);
        let expected = disabled.identity();
        assert!(!live.event(
            NotificationEvent::Show(disabled),
            &output,
            &cfg,
            &mut history,
            &tx
        ));
        assert!(
            matches!(rx.try_recv(), Ok(NotificationCommand::Close { target, reason: CloseReason::Expired }) if target == expected)
        );
        assert!(live.stacks(cfg.position, Instant::now()).is_empty() && rx.is_empty());
        assert_eq!(history, [keep]);
    }
}
