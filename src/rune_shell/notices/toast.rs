//! One output's popups: a stack of toasts, or the pill above a fullscreen window.
//!
//! The surface keeps its place and size: Hyprland animates a new size by squeezing or stretching
//! what is on it. The toasts animate inside, and only their own rounded boxes take the pointer.

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use rune::{
    Align, Cursor, Cx, DisplayId, El, ExclusiveZone, OverlayPlacement, PointerPress, ScreenEdge,
    ScrollSpec, TextEdit, Tx, WaylandLayer,
};

use super::{PillNotice, Surface, hover};
use crate::{
    config::{AppConfig, NotificationPosition},
    motion::{Profile, Transition},
    notifications::{CloseReason, NotificationCommand},
    rune_shell::{
        icons::Icon,
        island::clip_lines,
        kit::{self, Colors, rect},
        layers, notification_command, styles,
        ui::{self, Frame, Me, State, View},
    },
    state::{Notification, NotificationIdentity, Urgency},
};

/// Room around the toasts for the shadow they cast.
const SHADOW: f32 = 40.;

/// Where a popup goes and how large it may get, in logical pixels of its output.
#[derive(Clone, Debug, PartialEq)]
struct Geometry {
    pill: bool,
    placement: OverlayPlacement,
    zone: ExclusiveZone,
    /// The pill, or the most the stack gets, without the room around it.
    size: (f32, f32),
    gap: f32,
    scale: f32,
}

impl Geometry {
    fn new(config: &AppConfig, monitor: &str, (width, height): (f32, f32)) -> Self {
        use NotificationPosition::*;
        let scale = config.shell.scale_for(monitor, width);
        let px = |value: f32| (value * scale).round();
        let position = config.notifications.position;
        let pill = position == Pill;
        let gap = px(config.notifications.gap.max(0) as f32);
        let edge = px(config.notifications.margin.max(0) as f32);
        let top = px(config.shell.top_margin as f32);
        let x = if position.is_corner() { edge } else { 0. }.min((width - 1.).max(0.));
        let y = match position {
            Pill => top,
            BelowPill => top + px(32.) + gap,
            _ => edge,
        }
        .min((height - 1.).max(0.));
        let max_height = (height - y.max(0.)).max(1.);
        let room = if pill { 0. } else { SHADOW };
        Self {
            pill,
            placement: OverlayPlacement::Edge {
                edge: match position {
                    BottomLeft | BottomRight => ScreenEdge::Bottom,
                    _ => ScreenEdge::Top,
                },
                margin: y - room,
                align: match position {
                    Pill | BelowPill => Align::Center,
                    TopLeft | BottomLeft => Align::Start,
                    TopRight | BottomRight => Align::End,
                },
                inset: if position.is_corner() { x - room } else { 0. },
            },
            // Centered surfaces use physical island coordinates; respecting its
            // exclusive zone here would count the island height twice.
            zone: if position.is_corner() {
                ExclusiveZone::None
            } else {
                ExclusiveZone::Ignore
            },
            size: (
                px(if pill { 280. } else { 320. }).min(width - x).max(1.),
                if pill {
                    px(36.).min(max_height).max(1.)
                } else {
                    max_height
                },
            ),
            gap,
            scale,
        }
    }

    fn at_bottom(&self) -> bool {
        matches!(
            self.placement,
            OverlayPlacement::Edge {
                edge: ScreenEdge::Bottom,
                ..
            }
        )
    }

    fn surface(&self) -> (f32, f32) {
        let room = if self.pill { 0. } else { 2. * SHADOW };
        (self.size.0 + room, self.size.1 + room)
    }

    fn px(&self, value: f32) -> f32 {
        (value * self.scale).round()
    }
}

/// How popups come and go.
#[derive(Clone, Copy)]
struct Motion {
    enter: Profile,
    exit: Profile,
}

impl Motion {
    fn new(config: &AppConfig, pill: bool) -> Self {
        let shell = &config.shell;
        let resolve = |transition: Transition| {
            transition.resolve(shell.motion, !ui::reduce_motion(), shell.animation_ms)
        };
        let (enter, exit) = if pill {
            (Transition::ContentIn, Transition::ContentOut)
        } else {
            (Transition::ContainerExpand, Transition::ContainerCollapse)
        };
        Self {
            enter: resolve(enter),
            exit: resolve(exit),
        }
    }
}

/// A value on its way from where it was when its target last changed.
#[derive(Clone, Copy)]
struct Tween {
    from: f32,
    to: f32,
    since: Instant,
    profile: Profile,
}

impl Tween {
    fn at(value: f32, now: Instant, profile: Profile) -> Self {
        Self {
            from: value,
            to: value,
            since: now,
            profile,
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.since)
    }

    fn value(&self, now: Instant) -> f32 {
        self.from + (self.to - self.from) * self.profile.progress(self.elapsed(now)) as f32
    }

    fn resting(&self, now: Instant) -> bool {
        self.from == self.to || self.profile.is_complete(self.elapsed(now))
    }

    fn head_for(&mut self, to: f32, now: Instant, profile: Profile) {
        if self.to != to {
            *self = Self {
                from: self.value(now),
                to,
                since: now,
                profile,
            };
        }
    }
}

struct Row {
    notice: Rc<Notification>,
    /// The toast's own height, unknown until its first layout.
    height: Option<Tween>,
    /// How far it has come in, from 0 to 1.
    shown: Tween,
    leaving: bool,
}

impl Row {
    fn enter(notice: Rc<Notification>, now: Instant, motion: Motion) -> Self {
        Self {
            notice,
            height: None,
            shown: Tween::at(0., now, motion.enter),
            leaving: false,
        }
    }

    fn leave(mut self, now: Instant, motion: Motion) -> Self {
        self.leaving = true;
        self.shown.head_for(0., now, motion.exit);
        self
    }

    fn measured(&mut self, height: f32, now: Instant, motion: Motion) -> bool {
        if self.leaving || self.height.is_some_and(|h| (h.to - height).abs() < 0.5) {
            return false;
        }
        match &mut self.height {
            Some(current) => {
                let profile = if height > current.to {
                    motion.enter
                } else {
                    motion.exit
                };
                current.head_for(height, now, profile);
            }
            None => {
                self.height = Some(Tween::at(height, now, motion.enter));
                self.shown.head_for(1., now, motion.enter);
            }
        }
        true
    }

    fn resting(&self, now: Instant) -> bool {
        self.shown.resting(now) && self.height.is_none_or(|height| height.resting(now))
    }
}

/// Take over `notices`, top to bottom. Toasts that are gone leave where they are, and a
/// replacement in the same place keeps its row.
fn merge(rows: &mut Vec<Row>, notices: &[Rc<Notification>], now: Instant, motion: Motion) {
    let mut old = std::mem::take(rows);
    for notice in notices {
        let staying = old
            .iter()
            .position(|row| !row.leaving && row.notice.identity() == notice.identity())
            .or_else(|| {
                let next = old.iter().position(|row| !row.leaving)?;
                (old[next].notice.id == notice.id).then_some(next)
            });
        if let Some(index) = staying {
            rows.extend(old.drain(..index).map(|row| row.leave(now, motion)));
            let mut row = old.remove(0);
            row.notice = notice.clone();
            rows.push(row);
        } else {
            // Shown again before it was gone: one row per notification.
            for rows in [&mut *rows, &mut old] {
                rows.retain(|row| row.notice.identity() != notice.identity());
            }
            rows.push(Row::enter(notice.clone(), now, motion));
        }
    }
    rows.extend(old.into_iter().map(|row| row.leave(now, motion)));
}

/// The visible height of each row's toast, and of the gap below it. The gap is only there while
/// another toast follows.
fn slots(rows: &[Row], gap: f32, extent: impl Fn(&Row) -> (f32, f32)) -> Vec<(f32, f32)> {
    let mut below = 0f32;
    let mut slots: Vec<_> = rows
        .iter()
        .rev()
        .map(|row| {
            let (shown, height) = extent(row);
            let slot = (shown * height, gap * shown.min(below));
            below = below.max(shown);
            slot
        })
        .collect();
    slots.reverse();
    slots
}

fn total(slots: &[(f32, f32)]) -> f32 {
    slots.iter().map(|(height, gap)| height + gap).sum()
}

/// A mapped popup surface.
pub(super) struct Popup {
    pub id: u64,
    geometry: Geometry,
    layer: WaylandLayer,
    surface: ui::Surface<Stack>,
}

impl Popup {
    /// Show `rows` on an output, on its `old` popup if that is still in the right place.
    pub(super) fn present(
        old: Option<Self>,
        id: impl FnOnce() -> u64,
        display: &DisplayId,
        rows: &[Rc<Notification>],
        config: &AppConfig,
        (monitor, output): (&str, (f32, f32)),
        overlay: bool,
    ) -> Self {
        let geometry = Geometry::new(config, monitor, output);
        let motion = Motion::new(config, geometry.pill);
        let layer = if overlay {
            WaylandLayer::Overlay
        } else {
            WaylandLayer::Top
        };
        if let Some(mut popup) = old.filter(|popup| popup.geometry == geometry) {
            let moved = popup.layer != layer;
            if moved {
                popup.layer = layer;
                popup.surface.handle().set_wayland_layer(layer);
            }
            popup.surface.update(|stack| {
                stack.set(rows, motion);
                if moved {
                    // Toasts that don't belong above a fullscreen window must not fade there.
                    stack.rows.retain(|row| !row.leaving);
                }
            });
            return popup;
        }
        let id = id();
        let mut stack = Stack {
            id,
            display: display.clone(),
            geometry: geometry.clone(),
            padding: 0.,
            rows: vec![],
            motion,
            now: Instant::now(),
        };
        stack.set(rows, motion);
        let namespace = if geometry.pill {
            "mithshell-notification-overlay"
        } else {
            "mithshell-notifications"
        };
        let spec = layers::spec(namespace, display, geometry.placement, geometry.surface())
            .wayland_layer(layer)
            .exclusive_zone(geometry.zone);
        Self {
            id,
            geometry,
            layer,
            surface: ui::Surface::open(spec, stack),
        }
    }

    /// Let every row leave.
    pub(super) fn clear(&self, config: &AppConfig) {
        let motion = Motion::new(config, self.geometry.pill);
        self.surface.update(|stack| stack.set(&[], motion));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.surface.read().rows.is_empty()
    }
}

struct Stack {
    id: u64,
    display: DisplayId,
    geometry: Geometry,
    /// What a style sheet adds around the rows.
    padding: f32,
    rows: Vec<Row>,
    motion: Motion,
    /// The time this frame shows.
    now: Instant,
}

impl Stack {
    fn set(&mut self, notices: &[Rc<Notification>], motion: Motion) {
        let now = Instant::now();
        self.motion = motion;
        merge(&mut self.rows, notices, now, motion);
        if self.geometry.pill {
            for row in &mut self.rows {
                row.measured(self.geometry.size.1, now, motion);
            }
        }
        self.settle(now);
    }

    fn settle(&mut self, now: Instant) {
        self.now = now;
        self.rows
            .retain(|row| !(row.leaving && row.shown.resting(now)));
    }

    fn slots(&self) -> Vec<(f32, f32)> {
        slots(&self.rows, self.geometry.gap, |row| {
            let height = row.height.map_or(0., |height| height.value(self.now));
            (row.shown.value(self.now), height)
        })
    }

    /// The most the rows take until they rest.
    fn room(&self) -> f32 {
        total(&slots(&self.rows, self.geometry.gap, |row| {
            let most = |tween: Tween| tween.value(self.now).max(tween.to);
            (most(row.shown), row.height.map_or(0., most))
        }))
    }

    fn scrolls(&self) -> bool {
        self.room() + self.padding > self.geometry.size.1
    }

    fn measured(&mut self, revision: u64, height: f32, tx: &mut Tx) {
        let row = self
            .rows
            .iter_mut()
            .find(|row| row.notice.revision == revision);
        // Rune also reports every move.
        if !row.is_some_and(|row| row.measured(height, Instant::now(), self.motion)) {
            tx.live_only();
        }
    }

    fn pill(&self) -> El {
        let (width, height) = self.geometry.size;
        let radius = height / 2.;
        let colors = Colors::from(&*styles::palette());
        let face = rune::el()
            .size(width, height)
            .border(1., colors.outline.into())
            .border_layout()
            .fill(colors.surface.into());
        let face = styles::apply("box.island-surface", face)
            .radius(radius)
            .clip_rounded(radius)
            .children(self.rows.iter().map(|row| {
                let pill = face_of(
                    &row.notice,
                    &self.display,
                    Surface::Popup(self.id),
                    self.geometry.scale * 16.,
                );
                let layer = rune::el()
                    .key(row.notice.revision.to_string())
                    .pin(Some(0.), Some(0.), Some(0.), Some(0.))
                    .layer_opacity(row.shown.value(self.now))
                    .child(pill);
                if row.leaving { layer.inert() } else { layer }
            }));
        let mut region = Vec::new();
        if self.rows.iter().any(|row| !row.leaving) {
            kit::rounded_region(rect(0., 0., width, height), radius, radius, &mut region);
        }
        // One notification crossfades into the next without the pill itself fading.
        let shown: f32 = self.rows.iter().map(|row| row.shown.value(self.now)).sum();
        rune::el()
            .size(width, height)
            .layer_opacity(shown.min(1.))
            .children(kit::input(&region))
            .child(face)
    }

    fn style(&self, row: &Row) -> (&'static str, f32) {
        let path = if row.notice.urgency == Urgency::Critical {
            "box.notification-stack box.notification-toast.urgency-critical"
        } else {
            "box.notification-stack box.notification-toast"
        };
        let radius = styles::radius(path).unwrap_or(self.geometry.px(16.));
        (path, radius)
    }

    /// The shadow of a toast that shows `visible` of its height `top` below the first one.
    fn shade(&self, row: &Row, top: f32, visible: f32) -> El {
        let (path, radius) = self.style(row);
        let bounds = rune::el()
            .key(format!("shade-{}", row.notice.revision))
            .pin(Some(0.), Some(top), Some(0.), None)
            .h(visible)
            .layer_opacity(row.shown.value(self.now));
        styles::cast_shadow(path, bounds, radius.min(visible / 2.))
    }

    fn toast(&self, me: &Me<Self>, row: &Row, (visible, gap): (f32, f32)) -> El {
        let n = &row.notice;
        let g = &self.geometry;
        let (path, radius) = self.style(row);
        let resting = row.height.is_none_or(|height| height.resting(self.now));
        let height = row.height.map_or(0., |height| height.value(self.now));
        let mut card = card(n, path, g)
            .radius(radius)
            .clip_rounded(radius)
            .on_secondary_press({
                let target = n.identity();
                move |_: &mut State, _: PointerPress, _: &mut Tx| {
                    notification_command(dismiss(target));
                }
            });
        if resting {
            let revision = n.revision;
            card = card.on_layout_tx(me.on_with(move |stack, [_, _, _, height]: [f32; 4], tx| {
                stack.measured(revision, height, tx);
            }));
        } else {
            card = card.h(height);
        }
        let mut region = Vec::new();
        if !row.leaving {
            kit::rounded_region(rect(0., 0., g.size.0, height), radius, radius, &mut region);
        }
        // It comes out of the edge of the screen, or of the toast below.
        let top = if g.at_bottom() { 0. } else { visible - height };
        let layer = rune::col()
            .pin(Some(0.), Some(top), Some(0.), None)
            .layer_opacity(row.shown.value(self.now))
            .children(kit::input(&region))
            .child(card);
        let layer = if row.leaving {
            layer.inert()
        } else {
            track_hover(layer, &self.display, n.identity(), Surface::Popup(self.id))
        };
        rune::el()
            .key(n.revision.to_string())
            .w_full()
            .h(visible + gap)
            .clip_y()
            .child(layer)
    }
}

impl View for Stack {
    fn poll(&mut self, _: &mut Tx) -> Frame {
        self.settle(Instant::now());
        if self.rows.is_empty() {
            ui::defer(|shell, _| shell.notices.retire());
        }
        let moving = self.rows.iter().any(|row| !row.resting(self.now));
        if moving { Frame::Moving } else { Frame::Idle }
    }

    fn view(&self, me: &Me<Self>, _: &TextEdit, _: &mut Cx<State>) -> El {
        if self.geometry.pill {
            return self.pill();
        }
        let slots = self.slots();
        let rows_height = total(&slots);
        let mut top = 0.;
        let shades = self.rows.iter().zip(&slots).map(|(row, (visible, gap))| {
            let shade = self.shade(row, top, *visible);
            top += visible + gap;
            shade
        });
        // Shadows fall on the desktop, never on a neighboring toast's text, icon or controls.
        // A toast that has not been measured yet has no height here either.
        let toasts = rune::col().w_full().children(shades).children(
            self.rows
                .iter()
                .zip(&slots)
                .map(|(row, slot)| self.toast(me, row, *slot)),
        );
        let column = rune::col().w_full().child(toasts).on_layout_tx(me.on_with(
            move |stack, [_, _, _, height]: [f32; 4], tx| {
                let padding = (height - rows_height).max(0.);
                if (stack.padding - padding).abs() > 0.5 {
                    stack.padding = padding;
                } else {
                    tx.live_only();
                }
            },
        ));
        let column = styles::apply("box.notification-stack", column);
        let root = rune::col().w_full().h_full().padding(SHADOW).child(column);
        // Only a stack taller than its output scrolls.
        if self.scrolls() {
            root.scroll(ScrollSpec::default())
        } else if self.geometry.at_bottom() {
            root.justify_end()
        } else {
            root
        }
    }
}

// Bound text shaping independently of the unabridged worker payload and action keys.
fn preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut result: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

fn dismiss(target: NotificationIdentity) -> NotificationCommand {
    NotificationCommand::Close {
        target,
        reason: CloseReason::Dismissed,
    }
}

fn activate(n: &Notification, key: &str) -> NotificationCommand {
    NotificationCommand::InvokeAction {
        target: n.identity(),
        action_key: key.into(),
    }
}

fn control(element: El, label: String, command: NotificationCommand) -> El {
    element
        .role("button")
        .label(label)
        .cursor(Cursor::Pointer)
        .on_press(move |_: &mut State, _: &mut Tx| notification_command(command.clone()))
}

fn track_hover(
    element: El,
    display: &DisplayId,
    target: NotificationIdentity,
    surface: Surface,
) -> El {
    let display = display.clone();
    element.on_hover_change(move |_: &mut State, entered, _: &mut Tx| {
        hover(display.clone(), target, surface, entered);
    })
}

impl PillNotice {
    /// The face inside the island. `rem` is its root font size.
    pub(in crate::rune_shell) fn element(&self, rem: f32) -> El {
        face_of(&self.notice, &self.display, Surface::Island, rem)
    }
}

fn face_of(n: &Notification, display: &DisplayId, surface: Surface, rem: f32) -> El {
    const PILL: &str = "box.island-surface box.notification-content";
    let px = |value: f32| (value * rem / 16.).round();
    let c = Colors::from(&*styles::palette());
    let target = n.identity();
    let mut text = rune::col().grow(1.).shrink().child(
        styles::label_on_lines(
            &format!("{PILL} label.notification-app"),
            preview(&n.summary, 200),
            (px(18.), px(19.)),
            700.,
            c.text,
        )
        .truncate(),
    );
    if !n.body.is_empty() {
        text = text.child(
            styles::label_on_lines(
                &format!("{PILL} label.notification-body"),
                preview(&n.body, 240),
                (px(14.), px(15.)),
                400.,
                c.muted,
            )
            .truncate(),
        );
    }
    let label = format!("{}: {}", preview(&n.app_name, 80), preview(&n.summary, 200));
    let command = n
        .default_action()
        .map_or_else(|| dismiss(target), |action| activate(n, &action.key));
    let row = rune::row()
        .key(target.revision.to_string())
        .w_full()
        .h_full()
        .items_center()
        .gap(px(12.))
        .pl(px(16.))
        .pr(px(8.))
        .focus_fill(c.outline.into());
    let row = control(styles::apply(PILL, row), label, command)
        .on_secondary_press(move |_: &mut State, _: PointerPress, _: &mut Tx| {
            notification_command(dismiss(target));
        })
        .child(
            styles::foreign(
                n.app_icon.as_deref(),
                Icon::Bell,
                &format!("{PILL} image.notification-icon"),
                px(32.),
                c.primary,
            )
            .el(),
        )
        .child(text);
    track_hover(row, display, target, surface)
}

/// A toast with its styled frame.
fn card(n: &Notification, path: &str, g: &Geometry) -> El {
    let px = |value| g.px(value);
    let c = Colors::from(&*styles::palette());
    let mut text = rune::col().w_full().gap(px(2.)).child(
        styles::label_on_lines(
            &format!("{path} label.notification-toast-summary"),
            preview(&n.summary, 200),
            (px(20.), px(24.)),
            700.,
            c.text,
        )
        .truncate(),
    );
    if !n.body.is_empty() {
        const LINES: usize = 3;
        text = text.child(
            styles::label_on_lines(
                &format!("{path} label.notification-toast-body"),
                clip_lines(&preview(&n.body, 1024), LINES),
                (px(16.), px(20.)),
                400.,
                c.muted,
            )
            .wrap()
            .max_lines(LINES),
        );
    }
    if let Some(default) = n.default_action() {
        let label = preview(default.display_label(), 100);
        text = control(text, label, activate(n, "default"));
    }
    let mut column = rune::col().grow(1.).shrink().child(text);
    if !n.actions.is_empty() {
        let height = px(26.);
        let actions = rune::col()
            .w_full()
            .h(height * n.actions.len().min(2) as f32)
            .children(n.actions.iter().enumerate().map(|(index, action)| {
                let label = preview(action.display_label(), 100);
                let underline = rune::el()
                    .pin(Some(0.), Some(px(20.)), Some(0.), None)
                    .h(1.)
                    .fill(c.primary.into())
                    .group_opacity(0., 1.);
                let text = styles::label_on_lines(
                    &format!("{path} label"),
                    label.clone(),
                    (px(14.), height),
                    400.,
                    c.primary,
                );
                let row = rune::row()
                    .key(index.to_string())
                    .w_full()
                    .h(height)
                    .hover_group()
                    .child(rune::row().shrink().child(text.truncate()).child(underline));
                control(row, label, activate(n, &action.key))
            }));
        column = column.child(if n.actions.len() > 2 {
            actions.scroll(ScrollSpec::default())
        } else {
            actions
        });
    }
    let close_path = format!("{path} button.notification-toast-close");
    let close = rune::row().size(px(28.), px(28.)).center().radius(px(8.));
    let close = control(
        styles::hover(&close_path, close),
        "Dismiss notification".into(),
        dismiss(n.identity()),
    )
    .child(styles::chrome(Icon::Close, &close_path, "", px(16.), c.muted).el());
    let border = if n.urgency == Urgency::Critical {
        c.error
    } else {
        c.outline
    };
    let frame = rune::row()
        .label(preview(&n.app_name, 80))
        .w_full()
        .items_start()
        .gap(px(10.))
        .py(px(12.))
        .px(px(14.))
        .border(1., border.into())
        .border_layout()
        .fill(c.surface.into());
    styles::apply(path, frame)
        .child(
            styles::foreign(
                n.app_icon.as_deref(),
                Icon::Bell,
                &format!("{path} image.notification-toast-icon"),
                px(32.),
                c.primary,
            )
            .el(),
        )
        .child(column)
        .child(close)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::NotificationTimeout;

    fn notice(id: u32, revision: u64) -> Rc<Notification> {
        Rc::new(Notification {
            id,
            revision,
            app_name: "test".into(),
            app_icon: None,
            summary: format!("notice {revision}"),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: false,
            transient: false,
            timeout: NotificationTimeout::Never,
            actions: vec![],
            received_at_unix_seconds: 0,
        })
    }

    fn motion(ms: u64) -> Motion {
        let profile = Profile {
            duration: Duration::from_millis(ms),
            ..Profile::CONTAINER_EXPAND
        };
        Motion {
            enter: profile,
            exit: profile,
        }
    }

    fn revisions(rows: &[Row]) -> Vec<(u64, bool)> {
        rows.iter()
            .map(|row| (row.notice.revision, row.leaving))
            .collect()
    }

    #[test]
    fn below_pill_and_fullscreen_overlay_use_the_same_scaled_origin_as_the_island() {
        let mut config = AppConfig::default();
        config.shell.top_margin = 12;
        config.shell.exclusive_zone = 90;
        config.shell.monitor_scales.insert("DP-1".into(), 0.75);
        config.notifications.gap = 8;
        let output = (1920., 1080.);
        config.notifications.position = NotificationPosition::BelowPill;
        let stack = Geometry::new(&config, "DP-1", output);
        let top = |margin| OverlayPlacement::Edge {
            edge: ScreenEdge::Top,
            margin,
            align: Align::Center,
            inset: 0.,
        };
        assert_eq!(stack.placement, top(9. + 24. + 6. - SHADOW));
        assert_eq!(stack.zone, ExclusiveZone::Ignore);
        assert_eq!(stack.size.0, 240.);
        config.notifications.position = NotificationPosition::Pill;
        let overlay = Geometry::new(&config, "DP-1", output);
        assert!(overlay.pill);
        assert_eq!(overlay.placement, top(9.));
        assert_eq!(overlay.size, (210., 27.));
        assert_eq!(Geometry::new(&config, "DP-2", (3840., 2160.)).scale, 1.45);
    }

    #[test]
    fn corner_stacks_hug_their_corner_and_respect_the_reserved_space() {
        use NotificationPosition::*;
        let mut config = AppConfig::default();
        config.notifications.margin = 10;
        for (position, edge, align, at_bottom) in [
            (TopLeft, ScreenEdge::Top, Align::Start, false),
            (TopRight, ScreenEdge::Top, Align::End, false),
            (BottomLeft, ScreenEdge::Bottom, Align::Start, true),
            (BottomRight, ScreenEdge::Bottom, Align::End, true),
        ] {
            config.notifications.position = position;
            let stack = Geometry::new(&config, "DP-1", (1920., 1080.));
            assert_eq!(
                stack.placement,
                OverlayPlacement::Edge {
                    edge,
                    margin: 10. - SHADOW,
                    align,
                    inset: 10. - SHADOW
                }
            );
            assert_eq!(stack.zone, ExclusiveZone::None);
            assert_eq!(stack.at_bottom(), at_bottom);
            assert_eq!(stack.size.1, 1070.);
            // A margin larger than the output still leaves a valid surface.
            let tiny = Geometry::new(&config, "DP-1", (8., 8.));
            assert_eq!(tiny.size, (1., 1.));
        }
    }

    #[test]
    fn toasts_leave_in_place_and_a_replacement_only_keeps_a_place_it_still_has() {
        let now = Instant::now();
        let motion = motion(100);
        let mut rows = Vec::new();
        let show = |rows: &mut Vec<Row>, notices: &[(u32, u64)]| {
            let notices: Vec<_> = notices.iter().map(|&(id, rev)| notice(id, rev)).collect();
            merge(rows, &notices, now, motion);
            for row in rows.iter_mut() {
                row.measured(50., now, motion);
            }
            revisions(rows)
        };
        show(&mut rows, &[(3, 30), (2, 20), (1, 10)]);
        assert_eq!(
            show(&mut rows, &[(3, 30), (1, 10)]),
            [(30, false), (20, true), (10, false)]
        );
        // The newest one is replaced where it is; an older one moves to the top.
        assert_eq!(
            show(&mut rows, &[(3, 40), (1, 10)]),
            [(40, false), (20, true), (10, false)]
        );
        assert_eq!(
            show(&mut rows, &[(1, 50), (3, 40)]),
            [(50, false), (40, false), (20, true), (10, true)]
        );
        // One that comes back before it was gone is a single row again.
        assert_eq!(
            show(&mut rows, &[(1, 50), (3, 40), (2, 20)]),
            [(50, false), (40, false), (20, false), (10, true)]
        );
    }

    #[test]
    fn rows_make_room_as_they_come_and_go() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let motion = motion(100);
        let mut rows = Vec::new();
        merge(&mut rows, &[notice(1, 10)], start, motion);
        let sum = |rows: &[Row], now: Instant| {
            total(&slots(rows, 8., |row| {
                let height = row.height.map_or(0., |height| height.value(now));
                (row.shown.value(now), height)
            }))
        };
        assert_eq!(sum(&rows, start), 0.);
        assert!(rows[0].measured(50., start, motion));
        // Only a new height counts, not a move.
        assert!(!rows[0].measured(50.2, at(10), motion));
        assert!(!rows[0].resting(at(99)) && rows[0].resting(at(100)));
        assert_eq!(sum(&rows, at(100)), 50.);

        // The gap comes with the second toast and goes with it.
        merge(&mut rows, &[notice(2, 20), notice(1, 10)], at(100), motion);
        rows[0].measured(30., at(100), motion);
        let middle = sum(&rows, at(120));
        assert!(50. < middle && middle < 88.);
        assert_eq!(sum(&rows, at(200)), 88.);
        // Reversed halfway, it continues from where it is.
        merge(&mut rows, &[notice(1, 10)], at(120), motion);
        assert_eq!(revisions(&rows), [(20, true), (10, false)]);
        assert!((sum(&rows, at(120)) - middle).abs() < 0.01);
        assert_eq!(sum(&rows, at(220)), 50.);

        // A replacement in the same place moves to its new height.
        merge(&mut rows, &[notice(1, 30)], at(300), motion);
        let row = rows.last_mut().unwrap();
        assert!(row.measured(90., at(300), motion));
        assert_eq!(sum(&rows, at(300)), 50.);
        assert_eq!(sum(&rows, at(400)), 90.);
    }
}
