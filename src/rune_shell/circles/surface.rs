use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

use rune::{Cx, DisplayId, El, OverlayPlacement, OverlaySpec, PointerEvent, Spring, TextEdit, Tx};

use super::{Content, Placement, SelectMedia, Settings, history, tray};
use crate::{
    circle::{self, CircleSpec, Event, Frame, Mode, State as Slot, Visual},
    motion::{Profile, Transition},
    rune_shell::{
        ShellState,
        island::Island,
        kit::{self, Colors, Rect, rect},
        layers::{self, Host, Layered, Role},
        styles::{self, BorderFade, Rgba},
        tray_ui::TrayUi,
        ui::{self, Frame as Turn, Me, State, Task, View},
    },
};

/// Room below the tallest shape for the shadow it casts.
const SHADOW: f64 = 56.;
/// A closed tray menu covered the circle. The compositor takes this long to tell that the pointer
/// is back on it.
const MENU_GRACE: Duration = Duration::from_millis(150);

pub(super) fn border_width(scale: f32) -> f32 {
    if scale >= 1.6 {
        3.
    } else if scale >= 1.35 {
        2.
    } else {
        1.
    }
}

/// Where the surface lies on its output. It stays put while the circle and its input region move
/// inside it.
fn backing(place: Placement, side: usize, spec: CircleSpec) -> Rect {
    let pivot = place.pivot() as f32;
    let (x, width) = if side == 0 {
        (0., pivot)
    } else {
        (pivot, place.output.width - pivot)
    };
    let tallest = spec
        .full
        .map_or(0., |full| full.height)
        .max(spec.hover.height);
    let top = place.central.y.max(place.usable.y);
    let height = (top + tallest * f64::from(place.scale) + SHADOW).ceil() as f32;
    rect(x, 0., width.max(1.), height.min(place.output.height))
}

fn placement(backing: Rect) -> OverlayPlacement {
    OverlayPlacement::Rect {
        x: backing.x,
        y: backing.y,
        width: backing.width,
        height: backing.height,
    }
}

/// `frame` in the surface's coordinates. What is painted and what takes input both use it.
fn local(frame: Frame, backing: Rect) -> Frame {
    Frame {
        rect: circle::Rect {
            x: frame.rect.x - f64::from(backing.x),
            ..frame.rect
        },
        ..frame
    }
}

fn input(frame: Frame) -> Vec<Rect> {
    frame
        .input_rectangles()
        .into_iter()
        .map(|[x, y, w, h]| rect(x as f32, y as f32, w as f32, h as f32))
        .collect()
}

fn locked() -> bool {
    ui::model().read().locked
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
}

pub(super) struct Circle {
    /// Set before the first frame.
    me: Option<Me<Self>>,
    host: Host<Self>,
    owner: Me<Island>,
    select_media: SelectMedia,
    tray_ui: Rc<RefCell<TrayUi>>,
    settings: Rc<Settings>,
    side: usize,
    place: Placement,
    spec: CircleSpec,
    backing: Rect,
    /// In output coordinates.
    pub(super) frame: Frame,
    state: Slot,
    visual: Visual,
    presented: Mode,
    /// Of the history's page, or of the tray's icon row over its count.
    opacity: f32,
    animation: Option<Animation>,
    content: Content,
    inhibition: history::Inhibition,
    border: BorderFade,
    /// Whether a tray menu of this circle is open.
    menu: bool,
    /// Runs while the pointer may still come back from a tray menu that closed.
    uncovered: Option<Task>,
    raised: bool,
    /// What the island was last told about `full_active`.
    full: bool,
    /// A fullscreen window lies above the resting layer.
    covered: bool,
    /// Set while the pill is the launcher; the whole surface fades and stops taking input.
    hidden: bool,
    /// Whole-surface opacity, and its fade toward `hidden` (start value, start time, curve).
    veil: f32,
    veil_fade: Option<(f32, Instant, Profile)>,
}

impl Circle {
    #[allow(clippy::too_many_arguments)] // plain open plumbing; a params struct adds no clarity
    pub(super) fn new(
        side: usize,
        place: Placement,
        spec: CircleSpec,
        frame: Frame,
        content: Content,
        settings: &Rc<Settings>,
        tray_ui: &Rc<RefCell<TrayUi>>,
        owner: &Me<Island>,
        hidden: bool,
    ) -> Self {
        let mut state = Slot::new(matches!(content, Content::Notifications(_)));
        state.apply(Event::Content(true));
        let island = owner.clone();
        Self {
            me: None,
            host: Host::default(),
            owner: owner.clone(),
            select_media: Rc::new(move |service| {
                island.send(move |island, _| island.select_media_service(&service));
            }),
            tray_ui: tray_ui.clone(),
            settings: settings.clone(),
            side,
            place,
            spec,
            backing: backing(place, side, spec),
            frame,
            state,
            visual: spec
                .visual(Mode::Compact)
                .expect("a compact circle has a size"),
            presented: Mode::Compact,
            opacity: f32::from(!matches!(content, Content::Tray(_))),
            animation: None,
            content,
            inhibition: Default::default(),
            border: Default::default(),
            menu: false,
            uncovered: None,
            raised: false,
            full: false,
            covered: false,
            hidden,
            veil: f32::from(!hidden),
            veil_fade: None,
        }
    }

    pub(super) fn surface_spec(&self, display: &DisplayId) -> OverlaySpec<State> {
        layers::role_spec(
            if self.side == 0 {
                "mithshell-circle-left"
            } else {
                "mithshell-circle-right"
            },
            display,
            placement(self.backing),
            (self.backing.width, self.backing.height),
        )
    }

    fn me(&self) -> &Me<Self> {
        self.me.as_ref().expect("the circle is attached")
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

    /// Returns whether the circle looks different, as the other changes from `Circles` do.
    pub(super) fn refresh(
        &mut self,
        place: Placement,
        spec: CircleSpec,
        state: &ShellState,
        selected: Option<&str>,
        covered: bool,
    ) -> bool {
        let mut changed = self.content.refresh(state, selected);
        if matches!(self.content, Content::Notifications(_)) {
            let inhibition = history::Inhibition::read();
            changed |= inhibition != self.inhibition;
            self.inhibition = inhibition;
        }
        changed |= self.follow_menu();
        changed |= self.covered != covered;
        self.covered = covered;
        let mode = self.mode();
        let retarget = self.spec.visual(mode) != spec.visual(mode);
        let moved = self.place != place;
        self.place = place;
        self.spec = spec;
        if retarget {
            self.animate(mode);
        }
        if retarget || moved {
            let backing = backing(place, self.side, spec);
            if self.backing != backing {
                self.backing = backing;
                let surface = self.me().surface();
                surface.resize((backing.width, backing.height));
                surface.set_placement(Some(placement(backing)));
            }
            self.advance();
        }
        changed || retarget || moved
    }

    pub(super) fn lock_changed(&mut self, locked: bool) {
        if locked {
            // `poll` ends the animation once unlocked.
            self.event(Event::Dismiss);
            self.event(Event::Pointer(false));
        }
    }

    pub(super) fn set_raised(&mut self, raised: bool) -> bool {
        self.raised = raised;
        self.sync_role();
        false
    }

    pub(super) fn set_hidden(&mut self, hidden: bool) -> bool {
        if self.hidden == hidden {
            return false;
        }
        self.hidden = hidden;
        // Same curves as the pill's morph into and out of the launcher.
        let transition = if hidden {
            self.event(Event::Dismiss);
            self.event(Event::Pointer(false));
            Transition::LauncherOpen
        } else {
            Transition::LauncherClose
        };
        self.veil_fade = Some((self.veil, Instant::now(), self.profile(transition)));
        true
    }

    /// Keep the row open while one of its menus is. Returns whether the mode changed.
    fn follow_menu(&mut self) -> bool {
        let open = matches!(self.content, Content::Tray(_))
            && self.tray_ui.borrow().menu_open_on(self.me().surface());
        if self.menu == open {
            return false;
        }
        self.menu = open;
        if open {
            self.uncovered = None;
            return self.event(Event::Menu(self.mode() == Mode::HoverExpanded));
        }
        self.uncovered = Some(self.me().after(MENU_GRACE, |circle, _| {
            circle.uncovered = None;
            circle.event(Event::Menu(false));
        }));
        false
    }

    fn sync_role(&mut self) {
        let full = self.full_active();
        self.host.request(if locked() {
            Role::Resting
        } else if full {
            Role::Popup
        } else if self.raised {
            Role::Raised
        } else {
            Role::Resting
        });
        if self.full != full {
            self.full = full;
            self.owner.send(|island, _| island.circle_changed());
        }
    }

    /// Returns whether the mode changed.
    fn event(&mut self, event: Event) -> bool {
        if (self.hidden || locked()) && !matches!(event, Event::Dismiss | Event::Pointer(false)) {
            return false;
        }
        let previous = self.mode();
        self.state.apply(event);
        if self.mode() == previous {
            return false;
        }
        self.animate(previous);
        self.advance();
        self.sync_role();
        true
    }

    fn profile(&self, transition: Transition) -> Profile {
        transition.resolve(
            self.settings.motion,
            !ui::reduce_motion(),
            self.settings.animation_ms,
        )
    }

    fn animate(&mut self, previous: Mode) {
        let entering = self.mode() >= previous;
        let transition = match (&self.content, entering) {
            (Content::Media(_), true) => Transition::MediaEnter,
            (Content::Media(_), false) => Transition::MediaExit,
            (Content::Tray(_), true) => Transition::TrayEnter,
            (Content::Tray(_), false) => Transition::TrayExit,
            (Content::Notifications(_), true) => Transition::CircleEnter,
            (Content::Notifications(_), false) => Transition::CircleExit,
        };
        let mut from = self.visual;
        if matches!(self.content, Content::Tray(_)) {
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
            to: self
                .spec
                .visual(self.mode())
                .expect("a present circle has a size"),
            old_page: self.presented,
            start: Instant::now(),
            geometry: self.profile(transition),
            out: self.profile(Transition::ContentOut),
            incoming: self.profile(Transition::ContentIn),
            opacity: self.opacity,
        });
    }

    /// Sample the animation and lay the circle out beside the island.
    fn advance(&mut self) {
        let mode = self.mode();
        if let Some(animation) = &self.animation {
            let elapsed = animation.start.elapsed();
            self.visual = animation
                .from
                .interpolate(animation.to, animation.geometry.progress(elapsed));
            let switching = animation.old_page != mode;
            // The history's pages fade out and in, one after the other.
            let fades = matches!(self.content, Content::Notifications(_));
            let fading_out = fades && switching && elapsed < animation.out.duration;
            self.presented = if fading_out { animation.old_page } else { mode };
            self.opacity = if fading_out {
                animation.opacity * (1. - animation.out.progress(elapsed) as f32)
            } else if fades && switching {
                let incoming = elapsed.saturating_sub(animation.out.duration);
                animation.incoming.progress(incoming) as f32
            } else if fades {
                animation.opacity
                    + (1. - animation.opacity) * animation.incoming.progress(elapsed) as f32
            } else if matches!(self.content, Content::Tray(_)) {
                let target = f32::from(mode != Mode::Compact);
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
            if animation.geometry.is_complete(elapsed) && (!fades || elapsed >= fade_duration) {
                self.animation = None;
            }
        }
        if let Some(frame) = self.place.frame(self.side, self.spec, self.visual) {
            self.frame = frame;
        }
    }

    /// The CSS path of the circle's box.
    fn path(&self) -> &'static str {
        if self.mode() > Mode::Compact {
            "box.island-surface.circle-surface.circle-expanded"
        } else {
            "box.island-surface.circle-surface"
        }
    }

    fn border_default(&self, colors: Colors) -> Rgba {
        if self.mode() > Mode::Compact {
            colors.primary.alpha(0.35)
        } else {
            colors.outline
        }
    }

    /// How far a media circle has grown into its card.
    fn expansion(&self) -> f32 {
        let CircleSpec {
            diameter, hover, ..
        } = self.spec;
        ((self.visual.size.height - diameter) / (hover.height - diameter)).clamp(0., 1.) as f32
    }
}

impl View for Circle {
    fn attached(&mut self, me: &Me<Self>) {
        self.me = Some(me.clone());
        self.host.attach(me);
    }

    fn poll(&mut self, _: &mut Tx) -> Turn {
        let locked = locked();
        let mut moving = false;
        if locked {
            self.border = Default::default();
        } else {
            self.advance();
            moving |= self.animation.is_some();
            if let Some((from, start, profile)) = self.veil_fade {
                let elapsed = start.elapsed();
                let target = f32::from(!self.hidden);
                self.veil = from + (target - from) * profile.progress(elapsed) as f32;
                if profile.is_complete(elapsed) {
                    self.veil_fade = None;
                } else {
                    moving = true;
                }
            }
            let colors = Colors::from(&*styles::palette());
            moving |= self.border.step(self.path(), self.border_default(colors));
        }
        if let Content::Media(media) = &self.content {
            let me = Me::new(media, self.me().surface());
            let visible = !locked && self.veil > 0. && (!self.covered || self.raised);
            moving |= media.borrow_mut().poll(
                &me,
                self.place.scale,
                self.expansion(),
                &self.settings,
                visible,
            );
        }
        self.sync_role();
        if moving { Turn::Moving } else { Turn::Idle }
    }

    fn origin(&self) -> (f32, f32) {
        (self.backing.x, self.backing.y)
    }

    fn view(&self, me: &Me<Self>, _: &TextEdit, _: &mut Cx<State>) -> El {
        // Nothing of the desktop's stays readable or reachable while the session is locked.
        if self.veil == 0. || locked() {
            return rune::el();
        }
        let colors = Colors::from(&*styles::palette());
        let scale = self.place.scale;
        let frame = local(self.frame, self.backing);
        let radius = frame.radius as f32;
        let bounds = rect(
            frame.rect.x as f32,
            frame.rect.y as f32,
            frame.rect.width as f32,
            frame.rect.height as f32,
        );
        let path = self.path();
        let body = match &self.content {
            Content::Tray(items) => tray::view(
                items,
                &self.tray_ui,
                me.surface(),
                &self.settings.tray,
                self.presented,
                self.opacity,
                scale,
                colors,
                path,
            ),
            Content::Notifications(rows) => history::view(
                rows,
                self.settings.preview_count,
                self.presented,
                scale,
                14. * scale,
                colors,
                &self.inhibition,
                path,
                Rc::new(me.on(|circle, _| {
                    circle.event(Event::OpenFull);
                })),
            )
            .opacity(self.opacity),
            Content::Media(media) => media.borrow().view(
                &Me::new(media, me.surface()),
                bounds.size(),
                scale,
                self.expansion(),
                colors,
                path,
                &self.select_media,
            ),
        };
        let border = border_width(scale);
        let shape = styles::apply(
            path,
            bounds
                .place(rune::el())
                .border(border, self.border_default(colors).into())
                .border_layout()
                .fill(colors.surface.into()),
        );
        let shape = match self.border.color() {
            Some(color) => {
                let width = shape.vis.border_width();
                shape.border(width, color.into())
            }
            None => shape,
        };
        let region = if self.hidden {
            Vec::new()
        } else {
            input(frame)
        };
        let root = rune::el()
            .w_full()
            .h_full()
            // A fill lands with the text color on it, which has no spring.
            .motion(Spring::NONE)
            .on_window_focus(me.on_with(|circle, focused: bool, _| {
                if focused {
                    circle.host.focused();
                }
            }))
            .children(kit::input(&region))
            .on_pointer_move_local(me.on_with(|circle, _: PointerEvent, tx| {
                if !circle.event(Event::Pointer(true)) {
                    tx.live_only();
                }
            }))
            .on_hover_change(me.on_with(|circle, inside: bool, _| {
                circle.event(Event::Pointer(inside));
            }))
            .child(styles::cast_shadow(
                path,
                bounds.place(rune::el()).key("shade"),
                radius,
            ))
            .child(
                shape
                    .key("circle")
                    .radius(radius)
                    .clip_rounded(radius)
                    .child(body),
            );
        if self.veil < 1. {
            root.layer_opacity(self.veil)
        } else {
            root
        }
    }
}

impl Layered for Circle {
    fn dismiss(&mut self, _escape: bool, _: &mut Tx) {
        self.event(Event::Dismiss);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rune_shell::{circles::Reserved, kit::size};

    #[test]
    fn circles_stay_beside_the_island_until_hyprland_tells_its_new_reservation() {
        let output = size(1920., 1080.);
        let mut reserved = Reserved::default();
        let mut top = |edge, own_top| {
            let place = Placement::new(rect(850., 6., 220., 32.), output, 1.);
            place
                .constrain(reserved.follow([0, edge, 0, 0], own_top))
                .usable
                .y
        };
        assert_eq!(top(0, 79.), 0.);
        assert_eq!(top(79, 79.), 0.);
        assert_eq!(top(79, 54.), 0.); // Another resolution.
        assert_eq!(top(54, 54.), 0.);
        assert_eq!(top(74, 54.), 20.); // Another bar.
    }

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
        let output = size(900., 450.);
        for scale in [0.75, 1., 1.25, 1.9] {
            let place =
                Placement::new(rect(360., 6., 180., 32.), output, scale).constrain(Reserved {
                    edges: [160, 74, 15, 90],
                    own_top: 54.,
                });
            assert_eq!(place.usable.y, 20.);
            let surfaces = [0, 1].map(|side| backing(place, side, spec));
            assert_eq!(surfaces[0].x + surfaces[0].width, surfaces[1].x);
            assert_eq!(surfaces[1].x + surfaces[1].width, output.width);
            for width in [180., 201., 600.] {
                let mut place = place;
                place.central.x = (900. - width) / 2.;
                place.central.width = width;
                for (side, surface) in surfaces.into_iter().enumerate() {
                    assert_eq!(backing(place, side, spec), surface, "the surface stays put");
                    let compact_fits = side == 1 || width < 600.;
                    let frame = place.frame(side, spec, spec.visual(Mode::HoverExpanded).unwrap());
                    assert_eq!(frame.is_some(), compact_fits);
                    let Some(frame) = frame else { continue };
                    let inside = local(frame, surface);
                    assert_eq!(f64::from(surface.x) + inside.rect.x, frame.rect.x);
                    assert!(frame.rect.x >= 160. && frame.rect.x + frame.rect.width <= 885.);
                    assert_eq!(frame.rect.y, 20.);
                    let region = input(inside);
                    for band in &region {
                        assert!(band.x >= 0. && band.x + band.width <= surface.width);
                        assert!(band.y >= 20. && band.y + band.height <= surface.height);
                    }
                    let (x, y) = (inside.rect.x as f32, inside.rect.y as f32);
                    assert!(!region.iter().any(|band| band.contains(x, y)));
                }
            }
        }
    }
}
