use std::{
    cell::Cell,
    collections::HashMap,
    rc::{Rc, Weak},
};

use anyhow::{Context as _, Result};
use gpui::{
    App, Bounds, Context, DisplayId, Global, MouseButton, MouseDownEvent, MouseUpEvent, Pixels,
    Subscription, Window, canvas, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px,
};

use super::{Outputs, OwnedWindow, Role, options};

struct Action {
    role: Role,
    dismiss: Box<dyn Fn(&mut App)>,
}

struct Catcher {
    owners: Vec<Weak<Action>>,
    _geometry: Subscription,
}

impl Catcher {
    fn dismiss(&self, cx: &mut App) {
        // As in GTK, dismiss the full circle/menu first even if an independent
        // search was subsequently opened. For peers the last live owner wins.
        let action = self
            .owners
            .iter()
            .filter_map(Weak::upgrade)
            .max_by_key(|action| action.role == Role::Popup);
        if let Some(action) = action {
            let action = Rc::downgrade(&action);
            cx.defer(move |cx| {
                if let Some(action) = action.upgrade() {
                    (action.dismiss)(cx);
                }
            });
        }
    }

    fn open(display: DisplayId, cx: &mut App) -> Result<OwnedWindow<Self>> {
        let layer = LayerShellOptions {
            namespace: "mithshell-dismiss".into(),
            layer: Layer::Top,
            anchor: Anchor::all(),
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        };
        // GPUI echoes layer configure sizes as fixed requests. A zero-size
        // window can also get a fractional-scale event before its configure.
        // Use the compositor's positive logical size from the first commit.
        let mut extent =
            Outputs::logical_size(display, cx).context("no logical bounds for dismissal output")?;
        let handle = cx.open_window(options(display, extent, layer, cx)?, |window, cx| {
            cx.new(|cx| Self {
                owners: Vec::new(),
                _geometry: cx.observe_global_in::<Outputs>(window, move |_, window, cx| {
                    if let Some(size) = Outputs::logical_size(display, cx)
                        && size != extent
                    {
                        extent = size;
                        window.resize(size);
                    }
                }),
            })
        })?;
        Ok(OwnedWindow {
            handle,
            app: cx.to_async(),
        })
    }
}

impl Render for Catcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("outside-dismiss")
            .size_full()
            .on_click(cx.listener(|this, _, _, cx| {
                this.dismiss(cx);
            }))
    }
}

#[derive(Default)]
struct Catchers(HashMap<DisplayId, Weak<OwnedWindow<Catcher>>>);
impl Global for Catchers {}

/// All active owners on one output share a keyboard-inert Top surface. Dropping
/// the final owner unmaps it, including on detach, reload or output removal.
pub(in crate::gpui_shell) struct OutsideDismiss {
    pressed: Rc<Cell<bool>>,
    catcher: Rc<OwnedWindow<Catcher>>,
    _action: Rc<Action>,
}

impl OutsideDismiss {
    /// Use for an independently hosted launcher. Drop on successful detach.
    pub(in crate::gpui_shell) fn new(
        display: DisplayId,
        window: &Window,
        cx: &mut App,
        dismiss: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Result<Self> {
        let owner = window.window_handle();
        Self::open(display, Role::Modal, cx, move |cx| {
            let _ = owner.update(cx, |_, window, cx| dismiss(window, cx));
        })
    }

    pub(super) fn open(
        display: DisplayId,
        role: Role,
        cx: &mut App,
        dismiss: impl Fn(&mut App) + 'static,
    ) -> Result<Self> {
        let existing = cx
            .default_global::<Catchers>()
            .0
            .get(&display)
            .and_then(Weak::upgrade);
        let catcher = match existing {
            Some(catcher) => catcher,
            None => {
                let catcher = Rc::new(Catcher::open(display, cx)?);
                let all = &mut cx.default_global::<Catchers>().0;
                all.retain(|_, weak| weak.strong_count() != 0);
                all.insert(display, Rc::downgrade(&catcher));
                catcher
            }
        };
        let action = Rc::new(Action {
            role,
            dismiss: Box::new(dismiss),
        });
        catcher.handle.update(cx, |view, _, _| {
            view.owners.retain(|owner| owner.strong_count() != 0);
            view.owners.push(Rc::downgrade(&action));
        })?;
        Ok(Self {
            pressed: Rc::default(),
            catcher,
            _action: action,
        })
    }

    /// Hyprland may redirect a click to an exclusive surface, even with
    /// negative coordinates. Pass the exact rectangles used in set_input_region.
    pub(in crate::gpui_shell) fn listener(
        &self,
        region: Vec<Bounds<Pixels>>,
    ) -> impl IntoElement + use<> {
        let pressed = self.pressed.clone();
        // A rendered listener may outlive its owner. It must not keep the catcher mapped.
        let catcher = self.catcher.handle;
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                let region = Rc::new(region);
                let down_region = region.clone();
                let down = pressed.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    if phase.capture() && event.button == MouseButton::Left {
                        let outside = !down_region
                            .iter()
                            .any(|rect| rect.contains(&event.position));
                        down.set(outside);
                        if outside {
                            cx.stop_propagation();
                        }
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase.capture()
                        && event.button == MouseButton::Left
                        && pressed.replace(false)
                    {
                        cx.stop_propagation();
                        if !region.iter().any(|rect| rect.contains(&event.position)) {
                            let _ = catcher.update(cx, |view, _, cx| view.dismiss(cx));
                        }
                    }
                });
            },
        )
        .absolute()
    }
}
