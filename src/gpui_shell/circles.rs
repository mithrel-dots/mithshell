//! One independent layer per occupied side. Anchor to the output, never to an
//! animated child. Only the painted rounded rectangle accepts Wayland input.
mod expanded;
mod history;
mod media;
mod surface;
mod tray;

use gpui::{App, AppContext, Bounds, Context, DisplayId, Entity, Pixels, Size, Subscription};

use super::{ShellState, layers::LayerHandle, outputs::Outputs, tray_ui::TrayUi};
use crate::state::{Notification, TrayItem};
use crate::{
    circle::{self, CircleRequest, CircleSpec, Frame, Mode, Rect, Visual},
    config::{AppConfig, CircleModule, CirclesConfig, MotionConfig, TrayConfig},
};
pub(super) use expanded::Expanded;
use surface::Circle;

#[derive(Clone, Copy, PartialEq)]
struct Placement {
    central: Rect,
    usable: Rect,
    output: Size<Pixels>,
    scale: f32,
}

fn rect(bounds: Bounds<Pixels>) -> Rect {
    Rect {
        x: f32::from(bounds.origin.x) as f64,
        y: f32::from(bounds.origin.y) as f64,
        width: f32::from(bounds.size.width) as f64,
        height: f32::from(bounds.size.height) as f64,
    }
}

impl Placement {
    fn frame(self, side: usize, spec: CircleSpec, visual: Visual) -> Option<Frame> {
        let mut requests = [None; 2];
        requests[side] = Some(CircleRequest { spec, visual });
        circle::layout(self.central, self.usable, self.scale.into(), requests)[side]
    }

    // Left layers grow left from this point; right layers grow right. The
    // transparent interior gutter tracks central width without remapping.
    fn pivot(self) -> f64 {
        (self.central.x + self.central.width / 2.).round()
    }

    fn constrain(mut self, reserved: [i32; 4], own_top: f64) -> Self {
        let [left, top, right, bottom] = reserved.map(|n| f64::from(n.max(0)));
        let x = self.usable.x.max(left);
        let y = self.usable.y.max(top - own_top);
        let end = (self.usable.x + self.usable.width).min(f64::from(self.output.width) - right);
        let bottom =
            (self.usable.y + self.usable.height).min(f64::from(self.output.height) - bottom);
        self.usable = Rect {
            x,
            y,
            width: (end - x).max(0.),
            height: (bottom - y).max(0.),
        };
        self
    }
}

#[derive(Clone)]
struct Settings {
    tray: TrayConfig,
    preview_count: usize,
    motion: Option<MotionConfig>,
    animation_ms: u32,
    exclusive_zone: i32,
    top_margin: i32,
}

impl Settings {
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
            CircleModule::Media
                if state
                    .media
                    .as_ref()
                    .and_then(|m| m.player_for_service(selected))
                    .is_some_and(|p| {
                        !p.service.trim().is_empty() && !p.title.trim().is_empty()
                    }) =>
            {
                size(
                    crate::media::geometry::EXPANDED_WIDTH,
                    crate::media::geometry::EXPANDED_HEIGHT,
                )
            }
            _ => return None,
        };
        Some(CircleSpec {
            diameter: 32.,
            hover,
            full: (module == CircleModule::Notifications).then_some(size(420., 520.)),
        })
    }
}

pub(super) struct Circles {
    display: DisplayId,
    monitor: String,
    model: Entity<ShellState>,
    tray_ui: Entity<TrayUi>,
    modules: [CircleModule; 2],
    settings: Settings,
    placement: Option<Placement>,
    windows: [Option<LayerHandle<Circle>>; 2],
    selected_service: Option<String>,
    raised: bool,
    hidden: bool,
    full_active: bool,
    refresh_pending: bool,
    _model_changes: Subscription,
}

enum Content {
    Tray(Vec<TrayItem>),
    Notifications(Vec<Notification>),
    Media(media::Media),
}

impl Content {
    fn new(
        module: CircleModule,
        model: &Entity<ShellState>,
        selected: Option<&str>,
        cx: &App,
    ) -> Self {
        match module {
            CircleModule::Tray => Content::Tray(model.read(cx).tray.clone()),
            CircleModule::Notifications => {
                Content::Notifications(model.read(cx).notifications.clone())
            }
            CircleModule::Media => Content::Media(media::Media::new(model, selected, cx)),
            CircleModule::None => unreachable!("only present slots open windows"),
        }
    }
    fn refresh(&mut self, state: &ShellState, selected: Option<&str>) -> bool {
        match self {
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
        }
    }
}

impl Settings {
    fn new(config: &AppConfig) -> Self {
        Settings {
            tray: config.tray.clone(),
            preview_count: config.notifications.hover_preview_count,
            motion: config.shell.motion,
            animation_ms: config.shell.animation_ms,
            exclusive_zone: config.shell.exclusive_zone,
            top_margin: config.shell.top_margin,
        }
    }
}
impl Circles {
    /// The island owns this handle; reload and output removal drop it.
    pub(super) fn new(
        display: DisplayId,
        monitor: String,
        model: Entity<ShellState>,
        tray_ui: Entity<TrayUi>,
        config: &AppConfig,
        cx: &mut App,
    ) -> Option<Entity<Self>> {
        if config.circles == CirclesConfig::default() {
            return None;
        }
        Some(cx.new(|cx: &mut Context<Self>| {
            let subscription = cx.observe(&model, |host, _, cx| host.schedule_refresh(cx));
            cx.on_release(|host, cx| {
                for window in host.windows.iter_mut().filter_map(Option::take) {
                    let _ = window.get().update(cx, |_, w, _| w.remove_window());
                }
            })
            .detach();
            Self {
                display,
                monitor,
                model,
                tray_ui,
                modules: [config.circles.left, config.circles.right],
                settings: Settings::new(config),
                placement: None,
                windows: Default::default(),
                selected_service: None,
                raised: false,
                hidden: false,
                full_active: false,
                refresh_pending: false,
                _model_changes: subscription,
            }
        }))
    }

    /// Both bounds are output-local logical pixels. `central` follows the
    /// current painted island width at its resting top, even during motion.
    pub(super) fn place(
        &mut self,
        central: Bounds<Pixels>,
        usable: Bounds<Pixels>,
        scale: f32,
        cx: &mut Context<Self>,
    ) {
        let placement = Outputs::logical_size(self.display, cx).map(|output| Placement {
            central: rect(central),
            usable: rect(usable),
            output,
            scale,
        });
        if self.placement != placement {
            self.placement = placement;
            self.schedule_refresh(cx);
        }
    }

    pub(super) fn select_media(&mut self, service: Option<&str>, cx: &mut Context<Self>) {
        if self.modules.contains(&CircleModule::Media)
            && self.selected_service.as_deref() != service
        {
            self.selected_service = service.map(str::to_owned);
            self.schedule_refresh(cx);
        }
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh_pending {
            return;
        }
        self.refresh_pending = true;
        let owner = cx.weak_entity();
        // open_window renders synchronously. Let the invoking island release
        // its borrow before the media renderer reads that output's selection.
        cx.defer(move |cx| {
            let _ = owner.update(cx, Self::refresh);
        });
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_pending = false;
        if self.model.read(cx).locked.get() {
            return;
        }
        let placement = self.placement.map(|place| {
            let reserved = self
                .model
                .read(cx)
                .hyprland
                .monitor(&self.monitor)
                .map_or([0; 4], |m| m.reserved);
            // Our central layer already occupies the bar's top reservation.
            let scale = f64::from(place.scale);
            let zone = (f64::from(self.settings.exclusive_zone) * scale).round();
            let own_top = if zone > 0. {
                zone + (f64::from(self.settings.top_margin) * scale).round()
            } else {
                0.
            };
            place.constrain(reserved, own_top)
        });
        for (side, &module) in self.modules.iter().enumerate() {
            let request = placement.and_then(|placement| {
                let spec = self.settings.spec(
                    module,
                    self.model.read(cx),
                    self.selected_service.as_deref(),
                    placement.scale,
                )?;
                let compact = spec.visual(Mode::Compact)?;
                let frame = placement.frame(side, spec, compact)?;
                Some((placement, spec, frame))
            });
            let slot = &mut self.windows[side];
            let Some((placement, spec, frame)) = request else {
                if let Some(handle) = slot.take() {
                    let _ = handle.get().update(cx, |_, w, _| w.remove_window());
                }
                continue;
            };
            if let Some(handle) = slot.as_ref().map(|h| h.get()) {
                let margin = surface::anchor_margin(placement, side);
                if handle.read(cx).is_ok_and(|view| view.margin == margin) {
                    let _ = handle.update(cx, |view, window, cx| {
                        view.refresh(
                            placement,
                            spec,
                            &self.model,
                            self.selected_service.as_deref(),
                            window,
                            cx,
                        );
                    });
                    continue;
                }
                let _ = handle.update(cx, |_, w, _| w.remove_window());
            }
            *slot = match Circle::open(
                self.display,
                side,
                module,
                placement,
                spec,
                frame,
                &self.model,
                self.selected_service.as_deref(),
                &self.tray_ui,
                &self.settings,
                cx.weak_entity(),
                cx,
            ) {
                Ok(window) => {
                    if self.hidden {
                        let _ = window
                            .get()
                            .update(cx, |view, window, cx| view.set_hidden(true, window, cx));
                    }
                    Some(window)
                }
                Err(error) => {
                    log::warn!(
                        "cannot open {module:?} circle on {}: {error:#}",
                        self.monitor
                    );
                    None
                }
            };
        }
        self.sync_roles(cx);
    }

    pub(super) fn lock_changed(&mut self, locked: bool, cx: &mut Context<Self>) {
        for handle in self.windows.iter().flatten() {
            let _ = handle.get().update(cx, |circle, window, cx| {
                circle.lock_changed(locked, window, cx);
            });
        }
        if !locked {
            self.schedule_refresh(cx);
        }
    }

    pub(super) fn full_active(&self, cx: &App) -> bool {
        self.windows
            .iter()
            .flatten()
            .any(|h| h.get().read(cx).is_ok_and(Circle::full_active))
    }

    pub(super) fn set_raised(&mut self, raised: bool, cx: &mut Context<Self>) {
        if self.raised != raised {
            self.raised = raised;
            self.schedule_refresh(cx);
        }
    }

    /// Fade the circles out while the pill is the launcher, and back in after.
    pub(super) fn set_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.hidden == hidden {
            return;
        }
        self.hidden = hidden;
        for handle in self.windows.iter().flatten() {
            let _ = handle
                .get()
                .update(cx, |view, window, cx| view.set_hidden(hidden, window, cx));
        }
    }

    fn sync_roles(&mut self, cx: &mut Context<Self>) {
        let full = self.full_active(cx);
        if self.full_active != full {
            self.full_active = full;
            cx.notify();
        }
        let raised = self.raised || full;
        for h in self.windows.iter().flatten() {
            let _ = h.get().update(cx, |v, w, cx| v.role(raised, w, cx));
        }
    }

    pub(super) fn status(&self, cx: &App) -> serde_json::Value {
        use serde_json::json;
        let slots: Vec<_> = self
            .modules
            .iter()
            .zip(&self.windows)
            .map(|(module, slot)| {
                let circle = slot.as_ref().and_then(|window| window.get().read(cx).ok());
                let frame = circle.map(|view| {
                    let Frame { rect, radius } = view.frame;
                    json!({
                        "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height,
                        "radius": radius,
                    })
                });
                let mode = circle.map_or(Mode::Absent, Circle::mode);
                json!({
                    "module": module, "mode": format!("{mode:?}").to_lowercase(),
                    "present": frame.is_some(), "frame": frame,
                })
            })
            .collect();
        json!({"slots": slots})
    }
}
