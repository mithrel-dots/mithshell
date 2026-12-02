use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

use anyhow::{Context as _, Result};
use gpui::{
    App, Context, DisplayId, Global, Keystroke, MouseButton, MouseDownEvent, Subscription, Window,
    WindowId, canvas,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px,
};

use super::{Outputs, OwnedWindow, Role, options};

type Dismiss = dyn Fn(bool, &mut App);

struct Action {
    priority: u8,
    receives_escape: Box<dyn Fn(WindowId) -> bool>,
    dismiss: Box<Dismiss>,
}

#[derive(Default)]
struct Active(Weak<Stack>);
impl Global for Active {}

struct Stack {
    owners: RefCell<Vec<Weak<Action>>>,
    catchers: RefCell<HashMap<DisplayId, OwnedWindow<Catcher>>>,
    _displays: Subscription,
    _escape: Subscription,
}

pub(in crate::gpui_shell) fn is_escape(key: &Keystroke) -> bool {
    key.key == "escape" && !key.modifiers.modified()
}

impl Stack {
    fn get(cx: &mut App) -> Rc<Self> {
        if let Some(stack) = cx.default_global::<Active>().0.upgrade() {
            return stack;
        }
        let stack =
            Rc::new_cyclic(|weak: &Weak<Self>| {
                let displays = weak.clone();
                let escape = weak.clone();
                Self {
                    owners: RefCell::default(),
                    catchers: RefCell::default(),
                    _displays: cx.observe_displays(move |_, cx| {
                        if let Some(stack) = displays.upgrade() {
                            let watching_outputs = !stack.catchers.borrow().is_empty();
                            if watching_outputs && let Err(error) = stack.reconcile(cx) {
                                log::warn!("cannot map dismissal catcher: {error:#}");
                            }
                        }
                    }),
                    _escape: cx.intercept_keystrokes(move |event, window, cx| {
                        if is_escape(&event.keystroke)
                            && let Some(stack) = escape.upgrade()
                            && stack.owners.borrow().iter().filter_map(Weak::upgrade).any(
                                |action| {
                                    (action.receives_escape)(window.window_handle().window_id())
                                },
                            )
                        {
                            cx.stop_propagation();
                            stack.dismiss(true, cx);
                        }
                    }),
                }
            });
        cx.default_global::<Active>().0 = Rc::downgrade(&stack);
        stack
    }

    fn dismiss(&self, escape: bool, cx: &mut App) {
        // Grabbed menus are innermost, then expanded circles, then modal peers.
        // max_by_key takes the last owner on ties.
        let action = self
            .owners
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .max_by_key(|action| action.priority);
        if let Some(action) = action {
            let action = Rc::downgrade(&action);
            cx.defer(move |cx| {
                if let Some(action) = action.upgrade() {
                    (action.dismiss)(escape, cx);
                }
            });
        }
    }

    fn reconcile(self: &Rc<Self>, cx: &mut App) -> Result<()> {
        let displays = cx.displays();
        let mut catchers = self.catchers.borrow_mut();
        catchers.retain(|id, _| displays.iter().any(|d| d.id() == *id));
        for display in displays {
            if let std::collections::hash_map::Entry::Vacant(entry) = catchers.entry(display.id()) {
                entry.insert(Catcher::open(display.id(), Rc::downgrade(self), cx)?);
            }
        }
        Ok(())
    }
}

struct Catcher {
    stack: Weak<Stack>,
    _geometry: Subscription,
}

impl Catcher {
    fn open(display: DisplayId, stack: Weak<Stack>, cx: &mut App) -> Result<OwnedWindow<Self>> {
        let layer = LayerShellOptions {
            namespace: "mithshell-dismiss".into(),
            layer: Layer::Top,
            anchor: Anchor::all(),
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        };
        let mut extent =
            Outputs::logical_size(display, cx).context("no logical bounds for dismissal output")?;
        let handle = cx.open_window(options(display, extent, layer, cx)?, |window, cx| {
            cx.new(|cx| Self {
                stack,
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
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let stack = self.stack.clone();
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    if phase.capture()
                        && matches!(
                            event.button,
                            MouseButton::Left | MouseButton::Right | MouseButton::Middle
                        )
                        && let Some(stack) = stack.upgrade()
                    {
                        cx.stop_propagation();
                        stack.dismiss(false, cx);
                    }
                });
            },
        )
        .size_full()
    }
}

/// Lease for one dismissible surface; all leases share pointer catchers and Escape ordering.
pub(in crate::gpui_shell) struct Dismissal {
    stack: Rc<Stack>,
    _action: Rc<Action>,
}

impl Dismissal {
    pub(in crate::gpui_shell) fn layer(
        role: Role,
        window: impl Fn() -> WindowId + 'static,
        cx: &mut App,
        dismiss: impl Fn(bool, &mut App) + 'static,
    ) -> Result<Self> {
        let stack = Stack::get(cx);
        stack.reconcile(cx)?;
        Ok(Self::register(
            stack,
            u8::from(role == Role::Popup),
            move |id| id == window(),
            dismiss,
        ))
    }

    pub(in crate::gpui_shell) fn popup(
        window: &Window,
        parent: WindowId,
        grabbed: bool,
        cx: &mut App,
    ) -> Result<Self> {
        let stack = Stack::get(cx);
        // A native grab consumes outside presses. Accessibility openings have no grab serial.
        if !grabbed {
            stack.reconcile(cx)?;
        }
        let handle = window.window_handle();
        Ok(Self::register(
            stack,
            2,
            move |id| id == handle.window_id() || id == parent,
            move |_, cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            },
        ))
    }

    fn register(
        stack: Rc<Stack>,
        priority: u8,
        receives_escape: impl Fn(WindowId) -> bool + 'static,
        dismiss: impl Fn(bool, &mut App) + 'static,
    ) -> Self {
        let action = Rc::new(Action {
            priority,
            receives_escape: Box::new(receives_escape),
            dismiss: Box::new(dismiss),
        });
        let mut owners = stack.owners.borrow_mut();
        owners.retain(|owner| owner.strong_count() != 0);
        owners.push(Rc::downgrade(&action));
        drop(owners);
        Self {
            stack,
            _action: action,
        }
    }

    /// Catch Hyprland presses redirected to an exclusive surface outside its input region.
    pub(in crate::gpui_shell) fn attach(&self, window: &mut Window) {
        let stack = Rc::downgrade(&self.stack);
        let action = Rc::downgrade(&self._action);
        window.on_outside_press(move |cx| {
            if action.strong_count() != 0
                && let Some(stack) = stack.upgrade()
            {
                cx.stop_propagation();
                stack.dismiss(false, cx);
            }
        });
    }
}
