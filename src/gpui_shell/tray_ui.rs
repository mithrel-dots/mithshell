//! Shared controls for the dashboard, pill and circle. A menu is a Wayland
//! popup parented to the invoking surface; it does not enlarge its input region.
mod menu;

use std::{cell::Cell, rc::Rc};

use glib::variant::ToVariant;
use gpui::{
    AccessibleAction, AnyWindowHandle, App, Bounds, ClickEvent, Context, DispatchPhase, Div,
    Entity, MouseButton, Pixels, Render, Rgba, Role, ScrollDelta, ScrollEvent, ScrollHandle,
    Stateful, Subscription, Window, WindowHandle, canvas, div, fill, point, prelude::*, px, size,
};

use super::{
    ShellState, icons,
    island::{Colors, Island, run_permitted},
    styles,
};
use crate::{
    state::{TrayItem, TrayStatus},
    tray,
};
use menu::Menu;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Target {
    key: String,
    owner: String,
    path: String,
    id: String,
    menu: Option<String>,
    menu_only: bool,
}

impl From<&TrayItem> for Target {
    fn from(t: &TrayItem) -> Self {
        Self {
            key: t.key.clone(),
            owner: t.service.clone(),
            path: t.object_path.clone(),
            id: t.id.clone(),
            menu: t.menu_path.clone(),
            menu_only: t.item_is_menu,
        }
    }
}

impl Target {
    fn live(&self, items: &[TrayItem]) -> bool {
        items.iter().any(|t| {
            self.key == t.key
                && self.owner == t.service
                && self.id == t.id
                && self.path == t.object_path
                && self.menu == t.menu_path
                && self.menu_only == t.item_is_menu
        })
    }
}

pub(super) struct TrayUi {
    overview: bool,
    model: Entity<ShellState>,
    open: Option<OpenMenu>,
    _updates: Subscription,
}

struct OpenMenu {
    target: Target,
    parent: AnyWindowHandle,
    popup: WindowHandle<Menu>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    Primary,
    Secondary,
    Context,
    Scroll(i32, bool),
}

fn scroll_delta(delta: ScrollDelta) -> Option<Gesture> {
    // The Wayland GPUI backend reports three content-motion lines per notch;
    // GTK forwards ten SNI units per notch in the opposite (wheel) direction.
    let (x, y) = match delta {
        ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
        ScrollDelta::Lines(p) => (p.x, p.y),
    };
    let horizontal = x.abs() > y.abs();
    let axis = if horizontal { x } else { y };
    let amount = (axis * (-10. / 3.)).round() as i32;
    (amount != 0).then_some(Gesture::Scroll(amount, horizontal))
}

impl TrayUi {
    pub(super) fn new(model: Entity<ShellState>, overview: bool, cx: &mut Context<Self>) -> Self {
        let updates = cx.observe(&model, |this: &mut Self, model, cx| {
            if this
                .open
                .as_ref()
                .is_some_and(|menu| !menu.target.live(&model.read(cx).tray))
            {
                this.dismiss(cx);
            }
        });
        cx.on_release(|this, cx| this.close_window(cx)).detach();
        Self {
            model,
            overview,
            open: None,
            _updates: updates,
        }
    }

    pub(super) fn menu_open(&self) -> bool {
        self.open.is_some()
    }

    pub(super) fn menu_open_on(&self, window: &Window) -> bool {
        self.open
            .as_ref()
            .is_some_and(|menu| menu.parent == window.window_handle())
    }

    pub(super) fn island_menu_retired(&self, window: &Window, remaining: &[TrayItem]) -> bool {
        self.open.as_ref().is_some_and(|menu| {
            menu.parent.downcast::<Island>().is_some()
                && (menu.parent != window.window_handle() || !menu.target.live(remaining))
        })
    }

    fn close_window(&mut self, cx: &mut App) {
        if let Some(menu) = self.open.take() {
            let _ = menu.popup.update(cx, |_, w, _| w.remove_window());
        }
    }

    pub(super) fn dismiss(&mut self, cx: &mut Context<Self>) {
        if self.menu_open() {
            self.close_window(cx);
            cx.notify();
        }
    }

    fn dispatch(
        &mut self,
        target: &Target,
        gesture: Gesture,
        anchor: Bounds<Pixels>,
        grab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(permit) = super::action_permit(cx) else {
            return;
        };
        let state = self.model.read(cx);
        if state.locked.get() || !target.live(&state.tray) {
            return;
        }
        if (gesture == Gesture::Context || (gesture == Gesture::Primary && target.menu_only))
            && let Some(path) = target.menu.as_ref()
        {
            self.dismiss(cx);
            // A popup grab would take keyboard focus from the overview CLI.
            // Its previews have empty input regions, so dismissal catchers still work.
            let grab = grab && !self.overview;
            match Menu::open(target, path, anchor, grab, &self.model, permit, window, cx) {
                Ok(popup) => {
                    self.open = Some(OpenMenu {
                        target: target.clone(),
                        parent: window.window_handle(),
                        popup,
                    });
                    cx.notify();
                }
                Err(e) => log::warn!("could not open tray menu: {e:#}"),
            }
            return;
        }
        let service = target.owner.clone();
        let path = target.path.clone();
        run_permitted(cx, permit, move |permit| {
            let (method, params) = match gesture {
                Gesture::Primary => ("Activate", (0i32, 0i32).to_variant()),
                Gesture::Secondary => ("SecondaryActivate", (0i32, 0i32).to_variant()),
                Gesture::Context => ("ContextMenu", (0i32, 0i32).to_variant()),
                Gesture::Scroll(delta, horizontal) => {
                    ("Scroll", tray::scroll_params(delta, horizontal))
                }
            };
            tray::call_item_if(&service, &path, method, Some(&params), &|| {
                permit.is_current()
            })
        });
    }

    /// Paint from the laid-out viewport so resizing and partially visible icons
    /// are reflected in the thumb on the same frame.
    pub(super) fn scroll_indicator(
        scroll: &ScrollHandle,
        scale: f32,
        colors: Colors,
    ) -> impl IntoElement {
        let scroll = scroll.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let max = scroll.max_offset().x;
                let viewport = scroll.bounds().size.width;
                if max <= px(0.) || viewport <= px(0.) {
                    return;
                }
                let inset = px(8. * scale);
                let width = bounds.size.width - 2. * inset;
                if width > px(0.) {
                    let height = px(2. * scale);
                    let origin = point(bounds.left() + inset, bounds.bottom() - height - px(scale));
                    let thumb = (width * (viewport / (viewport + max)))
                        .max(px(6. * scale))
                        .min(width);
                    let offset = (width - thumb) * (-scroll.offset().x / max).clamp(0., 1.);
                    window.paint_quad(
                        fill(Bounds::new(origin, size(width, height)), colors.outline)
                            .corner_radii(height),
                    );
                    window.paint_quad(
                        fill(
                            Bounds::new(origin + point(offset, px(0.)), size(thumb, height)),
                            colors.primary,
                        )
                        .corner_radii(height),
                    );
                }

                // Give an overflowing viewport first refusal before the icon's SNI Scroll action.
                let scroll = scroll.clone();
                let view = window.current_view();
                window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture || !scroll.bounds().contains(&event.position)
                    {
                        return;
                    }
                    let delta = match event.delta {
                        ScrollDelta::Lines(p) => {
                            let d = if p.x.abs() > p.y.abs() { p.x } else { p.y };
                            viewport.max(px(96.)) * (d / 9.)
                        }
                        ScrollDelta::Pixels(p) => {
                            if p.x.abs() > p.y.abs() {
                                p.x
                            } else {
                                p.y
                            }
                        }
                    };
                    let x = (scroll.offset().x + delta).clamp(-max, px(0.));
                    scroll.set_offset(point(x, px(0.)));
                    cx.stop_propagation();
                    cx.notify(view);
                });
            },
        )
        .absolute()
        .inset_0()
        .size_full()
    }

    pub(super) fn button(
        ui: &Entity<Self>,
        item: &TrayItem,
        size: Pixels,
        color: Rgba,
        style: Option<(&App, &str)>,
    ) -> Stateful<Div> {
        let target = Target::from(item);
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let anchor = bounds.clone();
        let dispatch = {
            let ui = ui.clone();
            let target = target.clone();
            move |gesture, grab, w: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                ui.update(cx, |this, cx| {
                    this.dispatch(&target, gesture, anchor.get(), grab, w, cx)
                });
            }
        };
        let click = dispatch.clone();
        let menu = dispatch.clone();
        let middle = dispatch.clone();
        let wheel = dispatch.clone();
        let keyboard = dispatch.clone();
        let accessible = dispatch.clone();
        let label = [&item.title, &item.id, &item.service]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default();
        let menu_only = item.item_is_menu && item.menu_path.is_some();
        let attention = item.status == TrayStatus::NeedsAttention;
        let mut button = div()
            .on_children_prepainted(move |children, _, _| {
                if let Some(b) = children.first() {
                    bounds.set(*b);
                }
            })
            // A press on a disappearing registration must not become a release
            // on the replacement button at the same position.
            .id(("tray-item", gpui::hash(&target)))
            .role(Role::Button)
            .aria_label(label)
            .aria_keyshortcuts("Enter Shift+Enter Shift+F10 ArrowUp ArrowDown ArrowLeft ArrowRight")
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .flex_none()
            .size(size + px(8.))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .when(attention, |s| {
                s.border_1().border_color(color)
            })
            .map(|s| {
                let Some((cx, parent)) = style else {
                    return s
                        .hover(|s| s.bg(color.opacity(0.15)))
                        .focus_visible(|s| s.border_1().border_color(color))
                        .child(icons::tray(item, size, color));
                };
                let class = if attention { ".needs-attention" } else { "" };
                let path = format!("{parent} button.tray-icon{class}");
                styles::apply(cx, &path, s)
                    .hover(|s| styles::apply(cx, &format!("{path}:hover"), s))
                    .focus_visible(|s| styles::apply(cx, &format!("{path}:focus:focus-visible"), s.border_1().border_color(color)))
                    .child(styles::tray(
                        cx, item, &format!("{path} image"), size,
                        styles::foreground(cx, &path, color),
                    ))
            })
            .when_some(item.tooltip.clone(), |s, text| {
                let ui = ui.clone();
                s.aria_description(text.clone())
                    .tooltip(move |_, cx| {
                        let colors = Colors::from(&ui.read(cx).model.read(cx).palette);
                        cx.new(|_| Tooltip(text.clone(), colors)).into()
                    })
            })
            .on_click(move |_, w, cx| {
                cx.stop_propagation();
                if !menu_only {
                    click(Gesture::Primary, false, w, cx);
                }
            })
            .when(menu_only, |s| {
                let down = dispatch.clone();
                s.on_mouse_down(MouseButton::Left, move |_, w, cx| {
                    down(Gesture::Primary, true, w, cx)
                })
            })
            .on_mouse_down(MouseButton::Right, move |_, w, cx| {
                menu(Gesture::Context, true, w, cx)
            })
            .on_aux_click(move |event, w, cx| {
                if matches!(event, ClickEvent::Mouse(event) if event.up.button == MouseButton::Middle) {
                    middle(Gesture::Secondary, false, w, cx);
                }
            })
            .on_scroll(move |event, w, cx| {
                if let Some(gesture) = scroll_delta(event.delta) {
                    wheel(gesture, false, w, cx);
                }
            })
            .on_key_down(move |event, w, cx| {
                let k = &event.keystroke;
                let gesture = match k.key.as_str() {
                    "menu" => Gesture::Context,
                    "f10" if k.modifiers.shift => Gesture::Context,
                    "enter" if k.modifiers.shift => Gesture::Secondary,
                    "enter" | "space" if menu_only && !k.modifiers.modified() => Gesture::Primary,
                    "up" => Gesture::Scroll(-10, false),
                    "down" => Gesture::Scroll(10, false),
                    "left" => Gesture::Scroll(-10, true),
                    "right" => Gesture::Scroll(10, true),
                    _ => return,
                };
                keyboard(gesture, true, w, cx);
            })
            .on_a11y_action(AccessibleAction::ShowContextMenu, move |_, w, cx| {
                accessible(Gesture::Context, false, w, cx)
            });
        for (action, gesture) in [
            (AccessibleAction::Click, Gesture::Primary),
            (AccessibleAction::ScrollDown, Gesture::Scroll(10, false)),
            (AccessibleAction::ScrollUp, Gesture::Scroll(-10, false)),
            (AccessibleAction::ScrollRight, Gesture::Scroll(10, true)),
            (AccessibleAction::ScrollLeft, Gesture::Scroll(-10, true)),
        ] {
            let send = dispatch.clone();
            button = button.on_a11y_action(action, move |_, w, cx| send(gesture, false, w, cx));
        }
        let ui = ui.clone();
        button.on_mouse_down_out(move |_, window, cx| {
            if ui
                .read(cx)
                .open
                .as_ref()
                .is_some_and(|menu| menu.target == target && menu.parent == window.window_handle())
            {
                ui.update(cx, |this, cx| this.dismiss(cx));
            }
        })
    }
}

struct Tooltip(String, Colors);
impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(self.1.raised)
            .text_color(self.1.text)
            .child(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    #[test]
    fn wheel_uses_dominant_axis_and_gtk_direction() {
        assert_eq!(
            scroll_delta(ScrollDelta::Lines(point(-3., 0.))),
            Some(Gesture::Scroll(10, true))
        );
        assert_eq!(
            scroll_delta(ScrollDelta::Lines(point(3., 3.))),
            Some(Gesture::Scroll(-10, false))
        );
        assert_eq!(
            scroll_delta(ScrollDelta::Pixels(point(px(1.), px(-3.)))),
            Some(Gesture::Scroll(10, false))
        );
        assert_eq!(scroll_delta(ScrollDelta::default()), None);
    }
}
