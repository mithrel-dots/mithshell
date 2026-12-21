//! The side modules left and right of the island. Each occupied side has its own surface, anchored
//! to the output rather than to the animated island; only the painted rounded shape takes input.
mod expanded;
mod history;
mod media;
mod surface;
mod tray;

use std::{cell::RefCell, rc::Rc};

use rune::DisplayId;
use serde_json::{Value, json};

use super::{
    ShellState,
    island::Island,
    kit::{Rect, Size},
    outputs::Output,
    tray_ui::TrayUi,
    ui::{self, Me, Surface},
};
use crate::{
    circle::{self, CircleRequest, CircleSpec, Frame, Mode, Visual},
    config::{AppConfig, CircleModule, CirclesConfig, MotionConfig, TrayConfig},
    state::{Notification, TrayItem},
};
pub(super) use expanded::Expanded;
use surface::Circle;

#[derive(Clone, Copy, PartialEq)]
struct Placement {
    central: circle::Rect,
    usable: circle::Rect,
    output: Size,
    scale: f32,
}

impl Placement {
    fn new(central: Rect, output: Size, scale: f32) -> Self {
        Self {
            central: circle::Rect {
                x: central.x.into(),
                y: central.y.into(),
                width: central.width.into(),
                height: central.height.into(),
            },
            usable: circle::Rect {
                x: 0.,
                y: 0.,
                width: output.width.into(),
                height: output.height.into(),
            },
            output,
            scale,
        }
    }

    fn frame(self, side: usize, spec: CircleSpec, visual: Visual) -> Option<Frame> {
        let mut requests = [None; 2];
        requests[side] = Some(CircleRequest { spec, visual });
        circle::layout(self.central, self.usable, self.scale.into(), requests)[side]
    }

    /// The left surface ends here and the right one starts here, however wide the island is.
    fn pivot(self) -> f64 {
        (self.central.x + self.central.width / 2.).round()
    }

    fn constrain(mut self, Reserved { edges, own_top }: Reserved) -> Self {
        let [left, top, right, bottom] = edges.map(|n| f64::from(n.max(0)));
        let x = self.usable.x.max(left);
        let y = self.usable.y.max(top - own_top);
        let end = (self.usable.x + self.usable.width).min(f64::from(self.output.width) - right);
        let bottom =
            (self.usable.y + self.usable.height).min(f64::from(self.output.height) - bottom);
        self.usable = circle::Rect {
            x,
            y,
            width: (end - x).max(0.),
            height: (bottom - y).max(0.),
        };
        self
    }
}

struct Settings {
    tray: TrayConfig,
    preview_count: usize,
    motion: Option<MotionConfig>,
    animation_ms: u32,
    exclusive_zone: i32,
    top_margin: i32,
}

impl Settings {
    fn new(config: &AppConfig) -> Self {
        Self {
            tray: config.tray.clone(),
            preview_count: config.notifications.hover_preview_count,
            motion: config.shell.motion,
            animation_ms: config.shell.animation_ms,
            exclusive_zone: config.shell.exclusive_zone,
            top_margin: config.shell.top_margin,
        }
    }

    /// `None` while the module has nothing to show.
    fn spec(
        &self,
        module: CircleModule,
        state: &ShellState,
        selected: Option<&str>,
        scale: f32,
    ) -> Option<CircleSpec> {
        let size = |width, height| circle::Size { width, height };
        let hover = match module {
            CircleModule::Tray if self.tray.enabled && !state.tray.is_empty() => size(
                tray::metrics(scale, state.tray.len(), self.tray.max_expanded_icons).width,
                36.,
            ),
            // Disabling new deliveries on reload preserves actionable history.
            CircleModule::Notifications if !state.notifications.is_empty() => size(300., 250.),
            CircleModule::Media if media::snapshot(state, selected).0.is_some() => size(
                crate::media::geometry::EXPANDED_WIDTH,
                crate::media::geometry::EXPANDED_HEIGHT,
            ),
            _ => return None,
        };
        Some(CircleSpec {
            diameter: 32.,
            hover,
            full: (module == CircleModule::Notifications).then_some(size(420., 520.)),
        })
    }

    /// The part of the top reservation that is the island's own.
    fn own_top(&self, scale: f32) -> f64 {
        let scaled = |n: i32| (f64::from(n) * f64::from(scale)).round();
        match scaled(self.exclusive_zone) {
            zone if zone > 0. => zone + scaled(self.top_margin),
            _ => 0.,
        }
    }
}

/// The output's reserved edges as Hyprland last told them, with the island's own part of the top
/// one at that time. The island's reservation changes with the resolution, and Hyprland's news of
/// that only comes with some later event.
#[derive(Clone, Copy, Default)]
struct Reserved {
    edges: [i32; 4],
    own_top: f64,
}

impl Reserved {
    fn follow(&mut self, edges: [i32; 4], own_top: f64) -> Self {
        if self.edges != edges {
            *self = Self { edges, own_top };
        }
        *self
    }
}

/// Changes a service's player on the island that shows it.
type SelectMedia = Rc<dyn Fn(String)>;

enum Content {
    Tray(Vec<TrayItem>),
    Notifications(Vec<Notification>),
    /// A view of its own, as it loads covers and follows playback.
    Media(Rc<RefCell<media::Media>>),
}

impl Content {
    fn new(module: CircleModule) -> Option<Self> {
        Some(match module {
            CircleModule::Tray => Self::Tray(Vec::new()),
            CircleModule::Notifications => Self::Notifications(Vec::new()),
            CircleModule::Media => Self::Media(Rc::default()),
            CircleModule::None => return None,
        })
    }

    fn refresh(&mut self, state: &ShellState, selected: Option<&str>) -> bool {
        match self {
            Self::Tray(items) if *items != state.tray => items.clone_from(&state.tray),
            Self::Notifications(items) if *items != state.notifications => {
                items.clone_from(&state.notifications);
            }
            Self::Media(media) => return media.borrow_mut().refresh(state, selected),
            _ => return false,
        }
        true
    }
}

pub(super) struct Circles {
    display: DisplayId,
    monitor: String,
    owner: Me<Island>,
    tray_ui: Rc<RefCell<TrayUi>>,
    modules: [CircleModule; 2],
    settings: Rc<Settings>,
    surfaces: [Option<Surface<Circle>>; 2],
    selected_service: Option<String>,
    reserved: Reserved,
    raised: bool,
    hidden: bool,
}

impl Circles {
    /// `None` when no module is configured. Changes reach the island through `owner`.
    pub fn new(
        output: &Output,
        monitor: &str,
        tray_ui: &Rc<RefCell<TrayUi>>,
        config: &AppConfig,
        owner: &Me<Island>,
    ) -> Option<Self> {
        (config.circles != CirclesConfig::default()).then(|| Self {
            display: output.id.clone(),
            monitor: monitor.into(),
            owner: owner.clone(),
            tray_ui: tray_ui.clone(),
            modules: [config.circles.left, config.circles.right],
            settings: Rc::new(Settings::new(config)),
            surfaces: Default::default(),
            selected_service: None,
            reserved: Reserved::default(),
            raised: false,
            hidden: false,
        })
    }

    /// `central` is the resting pill in output coordinates: its current width at its resting top,
    /// even while it moves. The island calls this after every model change too.
    pub fn place(&mut self, central: Rect, output: Size, scale: f32) {
        let model = ui::model();
        let state = model.read();
        if state.locked {
            return;
        }
        let monitor = state.hyprland.monitor(&self.monitor);
        // The island already occupies the bar's top reservation.
        let reserved = self.reserved.follow(
            monitor.map_or([0; 4], |m| m.reserved),
            self.settings.own_top(scale),
        );
        let place = Placement::new(central, output, scale).constrain(reserved);
        let covered = monitor.is_some_and(|m| m.fullscreen);
        let selected = self.selected_service.as_deref();
        for (side, slot) in self.surfaces.iter_mut().enumerate() {
            let module = self.modules[side];
            let fits = self
                .settings
                .spec(module, &state, selected, scale)
                .and_then(|spec| {
                    let frame = place.frame(side, spec, spec.visual(Mode::Compact)?)?;
                    Some((spec, frame))
                });
            let Some((spec, frame)) = fits else {
                *slot = None;
                continue;
            };
            let surface = slot.get_or_insert_with(|| {
                let content = Content::new(module).expect("only present modules have a spec");
                let circle = Circle::new(
                    side,
                    place,
                    spec,
                    frame,
                    content,
                    &self.settings,
                    &self.tray_ui,
                    &self.owner,
                    self.hidden,
                );
                Surface::open(circle.surface_spec(&self.display), circle)
            });
            surface.update_if(|circle| circle.refresh(place, spec, &state, selected, covered));
        }
    }

    pub fn select_media(&mut self, service: Option<&str>) {
        if self.selected_service.as_deref() != service {
            self.selected_service = service.map(str::to_owned);
        }
    }

    pub fn lock_changed(&mut self, locked: bool) {
        for surface in self.surfaces.iter().flatten() {
            surface.update(|circle| circle.lock_changed(locked));
        }
    }

    /// Whether a module is expanded in full and holds the keyboard.
    pub fn full_active(&self) -> bool {
        self.surfaces
            .iter()
            .flatten()
            .any(|surface| surface.read().full_active())
    }

    pub fn set_raised(&mut self, raised: bool) {
        self.raised = raised;
        for surface in self.surfaces.iter().flatten() {
            surface.update_if(|circle| circle.set_raised(raised));
        }
    }

    /// Fade the circles out while the pill is the launcher, and back in after.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
        for surface in self.surfaces.iter().flatten() {
            surface.update_if(|circle| circle.set_hidden(hidden));
        }
    }

    pub fn status(&self) -> Value {
        let slots: Vec<_> = self
            .modules
            .iter()
            .zip(&self.surfaces)
            .map(|(module, surface)| {
                let circle = surface.as_ref().map(Surface::read);
                let frame = circle.as_ref().map(|circle| {
                    let Frame { rect, radius } = circle.frame;
                    json!({
                        "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height,
                        "radius": radius,
                    })
                });
                let mode = circle.map_or(Mode::Absent, |circle| circle.mode());
                json!({
                    "module": module, "mode": format!("{mode:?}").to_lowercase(),
                    "present": frame.is_some(), "frame": frame,
                })
            })
            .collect();
        json!({"slots": slots})
    }
}
