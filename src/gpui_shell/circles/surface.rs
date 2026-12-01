use std::time::Instant;

use gpui::{
    App, AppContext, Bounds, Context, DisplayId, Entity, FocusHandle, KeyDownEvent, MouseExitEvent,
    MouseMoveEvent, Pixels, Size, Subscription, WeakEntity, Window, canvas, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    point,
    prelude::*,
    px, rems, size,
};

pub(super) fn border_width(scale: f32) -> Pixels {
    px(if scale >= 1.6 {
        3.
    } else if scale >= 1.35 {
        2.
    } else {
        1.
    })
}

use super::{Circles, Placement, Settings, history, media, tray};
use crate::{
    circle::{self, CircleSpec, Event, Frame, Mode, State, Visual},
    config::CircleModule,
    gpui_shell::{
        ShellState,
        island::{
            Colors,
            motion::{Profile, Transition},
        },
        layers::{self, LayerHandle, LayerHost, LayerView},
        styles,
        tray_ui::TrayUi,
    },
    state::{Notification, TrayItem},
};

pub(super) fn anchor_margin(place: Placement, side: usize) -> Pixels {
    let pivot = px(place.pivot() as f32);
    if side == 0 {
        place.output.width - pivot
    } else {
        pivot
    }
}

/// Convert output coordinates to the fixed-anchor surface's logical space.
/// Window size, input bands, draw position and hit targets use this same frame.
fn local_frame(place: Placement, side: usize, frame: Frame) -> (Size<Pixels>, Frame) {
    let pivot = place.pivot();
    let rect = frame.rect;
    let (x, width) = if side == 0 {
        (rect.x, pivot)
    } else {
        (rect.x - pivot, f64::from(place.output.width) - pivot)
    };
    // Size follows the output, while the circle and input animate inside it.
    let size = size(px(width as f32).max(px(1.)), place.output.height);
    let frame = Frame {
        rect: circle::Rect { x, ..rect },
        ..frame
    };
    (size, frame)
}

fn input(frame: Frame) -> Vec<Bounds<Pixels>> {
    frame
        .input_rectangles()
        .into_iter()
        .map(|[x, y, w, h]| {
            Bounds::new(
                point(px(x as f32), px(y as f32)),
                size(px(w as f32), px(h as f32)),
            )
        })
        .collect()
}

enum Content {
    Tray(Vec<TrayItem>),
    Notifications(Vec<Notification>),
    Media(media::Media),
}

struct Animation {
    from: Visual,
    to: Visual,
    old_page: Mode,
    start: Instant,
    geometry: Profile,
    out: Profile,
    incoming: Profile,
    opacity: f32,
    fade: bool,
}

pub(super) struct Circle {
    layer: LayerHost<Self>,
    locked: bool,
    owner: WeakEntity<Circles>,
    full: bool,
    side: usize,
    module: CircleModule,
    place: Placement,
    pub(super) margin: Pixels,
    spec: CircleSpec,
    pub(super) frame: Frame,
    native_size: Size<Pixels>,
    presented: Mode,
    opacity: f32,
    state: State,
    visual: Visual,
    animation: Option<Animation>,
    content: Content,
    settings: Settings,
    tray_ui: Entity<TrayUi>,
    tray_scroll: gpui::ScrollHandle,
    focus: FocusHandle,
    colors: Colors,
    border_transition: styles::ColorTransition,
    inhibition: history::Inhibition,
    menu_changes: Option<Subscription>,
    /// Set while the pill is the launcher; the whole surface fades and stops taking input.
    hidden: bool,
    /// Whole-surface opacity, and its fade toward `hidden` (start value, start time, curve).
    veil: f32,
    veil_fade: Option<(f32, Instant, Profile)>,
}

impl Circle {
    #[allow(clippy::too_many_arguments)] // plain render/open plumbing; a params struct adds no clarity
    pub(super) fn open(
        display: DisplayId,
        side: usize,
        module: CircleModule,
        place: Placement,
        spec: CircleSpec,
        frame: Frame,
        model: &Entity<ShellState>,
        selected: Option<&str>,
        tray_ui: &Entity<TrayUi>,
        settings: &Settings,
        owner: WeakEntity<Circles>,
        cx: &mut App,
    ) -> anyhow::Result<LayerHandle<Self>> {
        let (native_size, _) = local_frame(place, side, frame);
        let margin = anchor_margin(place, side);
        let layer = LayerShellOptions {
            namespace: if side == 0 {
                "mithshell-circle-left"
            } else {
                "mithshell-circle-right"
            }
            .into(),
            layer: Layer::Top,
            anchor: Anchor::TOP
                | if side == 0 {
                    Anchor::RIGHT
                } else {
                    Anchor::LEFT
                },
            margin: Some(if side == 0 {
                (px(0.), margin, px(0.), px(0.))
            } else {
                (px(0.), px(0.), px(0.), margin)
            }),
            // The central island already reserves the bar's zone. Side circles
            // share its resting top, even when there are other reserved edges.
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        };
        let window = cx.open_window(
            LayerHost::<Circle>::options(display, native_size, layer.clone(), cx)?,
            |window, cx| {
                let content = match module {
                    CircleModule::Tray => Content::Tray(model.read(cx).tray.clone()),
                    CircleModule::Notifications => {
                        Content::Notifications(model.read(cx).notifications.clone())
                    }
                    CircleModule::Media => Content::Media(media::Media::new(model, selected, cx)),
                    CircleModule::None => unreachable!("only present slots open windows"),
                };
                cx.new(|cx: &mut Context<Self>| {
                    let mut state = State::new(module == CircleModule::Notifications);
                    state.apply(Event::Content(true));
                    let mut view = Self {
                        layer: LayerHost::new(display, layer, window),
                        locked: false,
                        owner,
                        full: false,
                        side,
                        module,
                        place,
                        margin,
                        spec,
                        frame,
                        native_size,
                        state,
                        presented: Mode::Compact,
                        visual: spec.visual(Mode::Compact).unwrap(),
                        animation: None,
                        opacity: if module == CircleModule::Tray { 0. } else { 1. },
                        colors: Colors::from(styles::palette(cx)),
                        border_transition: Default::default(),
                        inhibition: if module == CircleModule::Notifications {
                            history::Inhibition::read(cx)
                        } else {
                            Default::default()
                        },
                        settings: settings.clone(),
                        content,
                        tray_ui: tray_ui.clone(),
                        focus: cx.focus_handle(),
                        menu_changes: None,
                        tray_scroll: Default::default(),
                        hidden: false,
                        veil: 1.,
                        veil_fade: None,
                    };
                    view.attach_layer(window, cx);
                    view
                })
            },
        )?;
        Ok(window.read(cx)?.layer.window.clone())
    }

    pub(super) fn mode(&self) -> Mode {
        self.state.mode()
    }

    pub(super) fn full_active(&self) -> bool {
        self.mode() == Mode::FullExpanded
            || self.presented == Mode::FullExpanded
            || self
                .animation
                .as_ref()
                .is_some_and(|a| a.old_page == Mode::FullExpanded)
    }

    pub(super) fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.event(Event::Dismiss, window, cx);
    }

    pub(super) fn lock_changed(
        &mut self,
        locked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.locked = locked;
        if locked {
            self.event(Event::Dismiss, window, cx);
            self.event(Event::Pointer(false), window, cx);
            window.blur(cx);
            window.set_input_region(Some(&[]));
            self.layer
                .request(layers::Role::Resting, self.native_size, window, cx);
        } else {
            self.sync_input(window);
        }
        cx.notify();
    }

    pub(super) fn set_hidden(&mut self, hidden: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.hidden == hidden {
            return;
        }
        self.hidden = hidden;
        if hidden {
            self.event(Event::Dismiss, window, cx);
            self.event(Event::Pointer(false), window, cx);
        }
        self.sync_input(window);
        // Same curves as the pill's morph into and out of the launcher.
        let transition = if hidden {
            Transition::LauncherOpen
        } else {
            Transition::LauncherClose
        };
        let enabled = window.is_visible() && !cx.reduce_motion();
        let profile = transition.resolve(self.settings.motion, enabled, self.settings.animation_ms);
        self.veil_fade = Some((self.veil, Instant::now(), profile));
        cx.notify();
    }

    fn sync_input(&self, window: &mut Window) {
        if self.locked || self.hidden {
            window.set_input_region(Some(&[]));
        } else {
            window.set_input_region(Some(&input(
                local_frame(self.place, self.side, self.frame).1,
            )));
        }
    }

    pub(super) fn role(&mut self, raised: bool, window: &Window, cx: &mut Context<Self>) {
        if self.locked {
            return;
        }
        let tray = self.module == CircleModule::Tray;
        let hovered = self.mode() == Mode::HoverExpanded;
        let role = if self.full_active()
            || (tray && hovered && self.tray_ui.read(cx).menu_open_on(window))
        {
            layers::Role::Popup
        } else if tray && (raised || hovered) {
            // The press and the popup grab must land on the same native parent.
            layers::Role::MenuAnchor
        } else if raised {
            layers::Role::Raised
        } else {
            layers::Role::Resting
        };
        self.layer.request(role, self.native_size, window, cx);
    }

    fn sync_roles_later(&self, cx: &mut Context<Self>) {
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, Circles::sync_roles);
        });
    }

    pub(super) fn refresh(
        &mut self,
        place: Placement,
        spec: CircleSpec,
        model: &Entity<ShellState>,
        selected: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = model.read(cx);
        let colors = Colors::from(styles::palette(cx));
        let changed = match &mut self.content {
            Content::Tray(items) if items != &state.tray => {
                items.clone_from(&state.tray);
                true
            }
            Content::Notifications(items) if items != &state.notifications => {
                items.clone_from(&state.notifications);
                true
            }
            Content::Media(media) => media.refresh(state, selected),
            _ => false,
        };
        let inhibition = if self.module == CircleModule::Notifications {
            history::Inhibition::read(cx)
        } else {
            Default::default()
        };
        let changed = changed || colors != self.colors || inhibition != self.inhibition;
        self.inhibition = inhibition;
        self.colors = colors;
        let target_changed = self.spec.visual(self.mode()) != spec.visual(self.mode());
        self.spec = spec;
        if target_changed {
            self.animate(self.mode(), window.is_visible() && !cx.reduce_motion());
        }
        if self.place != place || target_changed {
            self.place = place;
            window.set_rem_size(px(16. * place.scale));
            self.advance(window, cx);
            cx.notify();
        } else if changed {
            cx.notify();
        }
    }

    pub(super) fn event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        if (self.locked || self.hidden) && !matches!(event, Event::Dismiss | Event::Pointer(false))
        {
            return;
        }
        let previous = self.mode();
        self.state.apply(event);
        if self.mode() == previous {
            return;
        }
        if self.mode() == Mode::FullExpanded {
            window.focus(&self.focus, cx);
        }
        self.animate(previous, window.is_visible() && !cx.reduce_motion());
        self.advance(window, cx);
        if self.module == CircleModule::Tray {
            self.sync_roles_later(cx);
        }
        cx.notify();
    }

    fn animate(&mut self, previous: Mode, enabled: bool) {
        let entering = self.mode() >= previous;
        let transition = match (self.module, entering) {
            (CircleModule::Media, true) => Transition::MediaEnter,
            (CircleModule::Media, false) => Transition::MediaExit,
            (CircleModule::Tray, true) => Transition::TrayEnter,
            (CircleModule::Tray, false) => Transition::TrayExit,
            (_, true) => Transition::CircleEnter,
            (_, false) => Transition::CircleExit,
        };
        let profile =
            |t: Transition| t.resolve(self.settings.motion, enabled, self.settings.animation_ms);
        let mut from = self.visual;
        if self.module == CircleModule::Tray {
            // The starting width on reversal is the actual, possibly clipped row.
            let scale = f64::from(self.place.scale);
            from.size = circle::Size {
                width: self.frame.rect.width / scale,
                height: self.frame.rect.height / scale,
            };
            from.radius = self.frame.radius / scale;
        }
        self.animation = Some(Animation {
            from,
            to: self.spec.visual(self.mode()).unwrap(),
            old_page: self.presented,
            start: Instant::now(),
            geometry: profile(transition),
            out: profile(Transition::ContentOut),
            incoming: profile(Transition::ContentIn),
            opacity: self.opacity,
            fade: self.module == CircleModule::Notifications,
        });
    }

    fn advance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(animation) = &self.animation {
            let elapsed = animation.start.elapsed();
            self.visual = animation
                .from
                .interpolate(animation.to, animation.geometry.progress(elapsed));
            let switching = animation.old_page != self.mode();
            let fading_out = animation.fade && switching && elapsed < animation.out.duration;
            self.presented = if fading_out {
                animation.old_page
            } else {
                self.mode()
            };
            self.opacity = if fading_out {
                animation.opacity * (1. - animation.out.progress(elapsed) as f32)
            } else if animation.fade && switching {
                animation
                    .incoming
                    .progress(elapsed.saturating_sub(animation.out.duration)) as f32
            } else if animation.fade {
                animation.opacity
                    + (1. - animation.opacity) * animation.incoming.progress(elapsed) as f32
            } else if self.module == CircleModule::Tray {
                let target = f32::from(self.mode() != Mode::Compact);
                let page = Profile {
                    duration: animation.incoming.duration.min(animation.geometry.duration),
                    ..animation.incoming
                };
                animation.opacity + (target - animation.opacity) * page.progress(elapsed) as f32
            } else {
                1.
            };
            let fade_duration = if switching {
                animation.out.duration + animation.incoming.duration
            } else {
                animation.incoming.duration
            };
            if animation.geometry.is_complete(elapsed)
                && (!animation.fade || elapsed >= fade_duration)
            {
                self.animation = None;
            }
        }
        let Some(frame) = self.place.frame(self.side, self.spec, self.visual) else {
            window.set_input_region(Some(&[]));
            return;
        };
        let (native_size, _) = local_frame(self.place, self.side, frame);
        // Origin changes can leave output coordinates equal while parameters
        // relative to the layer change (scale change, output reconfiguration).
        if native_size != self.native_size || self.frame != frame {
            if native_size != self.native_size {
                window.resize(native_size);
            }
            self.native_size = native_size;
            self.frame = frame;
            self.sync_input(window);
        }
        if self.full != self.full_active() {
            self.full = self.full_active();
            self.sync_roles_later(cx);
        }
    }
}

impl LayerView for Circle {
    const RETAIN_NATIVE_LAYER: bool = true;
    const THROTTLE_WHEN_INACTIVE: bool = false;

    fn layer_host(&mut self) -> &mut LayerHost<Self> {
        &mut self.layer
    }

    fn attach_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.set_rem_size(px(self.place.scale * 16.));
        // GPUI echoes the compositor's configure after notifying observers.
        cx.observe_window_bounds(window, |view, w, cx| {
            if w.viewport_size() != view.native_size {
                cx.on_next_frame(w, |view, w, _| w.resize(view.native_size));
            }
        })
        .detach();
        let input_region = if self.locked {
            vec![]
        } else {
            input(local_frame(self.place, self.side, self.frame).1)
        };
        window.set_input_region(Some(&input_region));
        if self.full_active() {
            window.focus(&self.focus, cx);
        }
        if self.module == CircleModule::Tray {
            let menu = cx.observe_in(&self.tray_ui, window, |view, ui, window, cx| {
                let open = ui.read(cx).menu_open_on(window);
                if !open && !window.is_window_hovered() {
                    view.event(Event::Pointer(false), window, cx);
                }
                view.event(
                    Event::Menu(open && view.mode() == Mode::HoverExpanded),
                    window,
                    cx,
                );
                view.sync_roles_later(cx);
            });
            self.menu_changes = Some(menu);
        }
    }

    fn dismiss_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tray_ui.read(cx).menu_open() {
            self.tray_ui.update(cx, TrayUi::dismiss);
        } else {
            self.dismiss(window, cx);
        }
    }
}

impl Render for Circle {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.locked {
            self.border_transition = Default::default();
            return div().size_full();
        }
        if self.animation.is_some() {
            self.advance(window, cx);
            if self.animation.is_some() {
                window.request_animation_frame();
            }
        }
        if let Some((from, start, profile)) = self.veil_fade {
            let target = if self.hidden { 0. } else { 1. };
            let elapsed = start.elapsed();
            self.veil = from + (target - from) * profile.progress(elapsed) as f32;
            if profile.is_complete(elapsed) {
                self.veil_fade = None;
            } else {
                window.request_animation_frame();
            }
        }
        let (_, frame) = local_frame(self.place, self.side, self.frame);
        let expanded = self.mode() > Mode::Compact;
        let surface = if expanded {
            "box.island-surface.circle-surface.circle-expanded"
        } else {
            "box.island-surface.circle-surface"
        };
        let body = match &self.content {
            Content::Tray(items) => tray::render(
                items,
                &self.tray_ui,
                &self.settings.tray,
                self.presented,
                self.opacity,
                self.place.scale,
                self.colors,
                &self.tray_scroll,
                surface,
                cx,
            )
            .into_any_element(),
            Content::Notifications(rows) => history::render(
                rows,
                self.settings.preview_count,
                self.presented,
                self.place.scale,
                self.colors,
                &self.inhibition,
                surface,
                cx,
            )
            .into_any_element(),
            Content::Media(media) => {
                let expansion = ((self.visual.size.height - self.spec.diameter)
                    / (self.spec.hover.height - self.spec.diameter))
                    .clamp(0., 1.) as f32;
                media::render(
                    media,
                    size(px(frame.rect.width as f32), px(frame.rect.height as f32)),
                    self.place.scale,
                    expansion,
                    surface,
                    &self.settings,
                    window,
                    cx,
                )
            }
        };
        // The compositor already hit-tested the rounded region. Element hover
        // can survive a popup grab, or flicker as a left-hand layer resizes.
        let enter =
            cx.listener(|this, _: &MouseMoveEvent, w, cx| this.event(Event::Pointer(true), w, cx));
        let leave =
            cx.listener(|this, _: &MouseExitEvent, w, cx| this.event(Event::Pointer(false), w, cx));
        div()
            .size_full()
            .relative()
            .opacity(self.veil)
            .track_focus(&self.focus)
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, _, w, _| {
                        w.on_mouse_event(move |e: &MouseMoveEvent, phase, w, cx| {
                            if phase.capture() {
                                enter(e, w, cx);
                            }
                        });
                        w.on_mouse_event(move |e: &MouseExitEvent, phase, w, cx| {
                            if phase.capture() {
                                leave(e, w, cx);
                            }
                        });
                    },
                )
                .absolute()
                .size_0(),
            )
            .children(
                self.layer
                    .outside
                    .as_ref()
                    .map(|outside| outside.listener(input(frame))),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => this.dismiss_layer(window, cx),
                    "tab" if event.keystroke.modifiers.shift => window.focus_prev(cx),
                    "tab" => window.focus_next(cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                div()
                    .id("circle")
                    .absolute()
                    .left(px(frame.rect.x as f32))
                    .top(px(frame.rect.y as f32))
                    .w(px(frame.rect.width as f32))
                    .h(px(frame.rect.height as f32))
                    .rounded(px(frame.radius as f32))
                    .overflow_hidden()
                    .border(border_width(self.place.scale))
                    .border_color(if expanded {
                        self.colors.primary.opacity(0.35)
                    } else {
                        self.colors.outline
                    })
                    .bg(self.colors.surface)
                    .text_color(self.colors.text)
                    .font_family("monospace")
                    .text_size(rems(0.875))
                    .map(|d| {
                        styles::paint_border(cx, window, surface, d, &mut self.border_transition)
                    })
                    .child(
                        div()
                            .size_full()
                            .when(self.module == CircleModule::Notifications, |d| {
                                d.opacity(self.opacity)
                            })
                            .child(body),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_paint_and_input_follow_the_island_inside_asymmetric_reservations() {
        let spec = CircleSpec {
            diameter: 32.,
            hover: circle::Size {
                width: 320.,
                height: 136.,
            },
            full: None,
        };
        let output = circle::Rect {
            x: 0.,
            y: 0.,
            width: 900.,
            height: 450.,
        };
        for scale in [0.75, 1., 1.25, 1.9] {
            let mut place = Placement {
                central: circle::Rect {
                    x: 360.,
                    y: 6.,
                    width: 180.,
                    height: 32.,
                },
                usable: output,
                output: size(px(900.), px(450.)),
                scale,
            }
            .constrain([160, 74, 15, 90], 54.);
            assert_eq!(place.usable.y, 20.);
            for width in [180., 201., 600.] {
                place.central.x = (900. - width) / 2.;
                place.central.width = width;
                for side in 0..2 {
                    let compact_fits = side == 1 || width < 600.;
                    let frame = place.frame(side, spec, spec.visual(Mode::HoverExpanded).unwrap());
                    assert_eq!(frame.is_some(), compact_fits);
                    let Some(frame) = frame else { continue };
                    let (extent, local) = local_frame(place, side, frame);
                    let origin = if side == 0 {
                        place.output.width - anchor_margin(place, side) - extent.width
                    } else {
                        anchor_margin(place, side)
                    };
                    assert_eq!(f64::from(origin) + local.rect.x, frame.rect.x);
                    assert!(frame.rect.x >= 160. && frame.rect.x + frame.rect.width <= 885.);
                    assert_eq!(frame.rect.y, 20.);
                    for band in input(local) {
                        assert!(band.left() >= px(0.) && band.right() <= extent.width);
                        assert!(band.top() >= px(20.) && band.bottom() <= extent.height);
                    }
                    let corner = point(px(local.rect.x as f32), px(local.rect.y as f32));
                    assert!(!input(local).iter().any(|r| r.contains(&corner)));
                }
            }
        }
    }
}
