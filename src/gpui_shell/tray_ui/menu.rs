use gpui::{
    FocusHandle, KeyDownEvent, Task, Toggled, WindowBounds, WindowKind, WindowOptions,
    popup::{PopupAnchor, PopupConstraintAdjustment, PopupGravity, PopupOptions},
    size,
};

use super::*;
use crate::{state::TrayMenuItem, tarragon::ActionPermit};

pub(super) struct Menu {
    target: Target,
    permit: ActionPermit,
    path: String,
    model: Entity<ShellState>,
    pages: Vec<TrayMenuItem>,
    fetch: Option<Task<()>>,
    focus: FocusHandle,
    first: FocusHandle,
    colors: Colors,
    _dismissal: Option<crate::gpui_shell::layers::Dismissal>,
}

impl Menu {
    #[allow(clippy::too_many_arguments)] // plain render/open plumbing; a params struct adds no clarity
    pub(super) fn open(
        target: &Target,
        path: &str,
        anchor: Bounds<Pixels>,
        grab: bool,
        model: &Entity<ShellState>,
        permit: ActionPermit,
        parent: &Window,
        cx: &mut Context<TrayUi>,
    ) -> anyhow::Result<WindowHandle<Self>> {
        let owner = cx.weak_entity();
        let rem = parent.rem_size();
        let display = parent.display(cx).map(|d| d.id());
        let parent_id = parent.window_handle().window_id();
        let colors = Colors::from(&model.read(cx).palette);
        let options = WindowOptions {
            display_id: display,
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Default::default(),
                size(rem * 14., rem * 2.),
            ))),
            titlebar: None,
            kind: WindowKind::AnchoredPopup(PopupOptions {
                parent: parent.window_handle(),
                anchor_rect: anchor,
                anchor: PopupAnchor::BottomLeft,
                gravity: PopupGravity::BottomRight,
                constraint_adjustment: PopupConstraintAdjustment::all(),
                offset: Default::default(),
                grab,
            }),
            ..Default::default()
        };
        let mut dismissal_error = None;
        let window = cx.open_window(options, |window, cx| {
            window.set_rem_size(rem);
            let popup = window.window_handle();
            let dismissal =
                crate::gpui_shell::layers::Dismissal::popup(window, parent_id, grab, cx)
                    .map_err(|error| dismissal_error = Some(error))
                    .ok();
            cx.new(|cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                cx.on_release(move |_, cx| {
                    cx.defer(move |cx| {
                        let _ = owner.update(cx, |ui, cx| {
                            if ui
                                .open
                                .as_ref()
                                .is_some_and(|menu| menu.popup.window_id() == popup.window_id())
                            {
                                ui.open = None;
                                cx.notify();
                            }
                        });
                    });
                })
                .detach();
                let mut menu = Menu {
                    target: target.clone(),
                    permit,
                    path: path.to_owned(),
                    model: model.clone(),
                    pages: vec![],
                    fetch: None,
                    focus,
                    first: cx.focus_handle().tab_stop(true),
                    colors,
                    _dismissal: dismissal,
                };
                menu.load(0, None, window, cx);
                menu
            })
        })?;
        if let Some(error) = dismissal_error {
            let _ = window.update(cx, |_, window, _| window.remove_window());
            return Err(error);
        }
        Ok(window)
    }

    fn load(
        &mut self,
        id: i32,
        known: Option<TrayMenuItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = self.target.owner.clone();
        let path = self.path.clone();
        let permit = self.permit.clone();
        window.focus(&self.focus, cx);
        let fetch = cx
            .background_executor()
            .spawn(async move { tray::submenu_layout(&owner, &path, id, &|| permit.is_current()) });
        self.fetch = Some(cx.spawn_in(window, async move |this, cx| {
            let result = fetch.await;
            let _ = this.update_in(cx, |menu, window, cx| {
                if !menu.permit.is_current() || !menu.target.live(&menu.model.read(cx).tray) {
                    window.remove_window();
                    return;
                }
                let page = match result {
                    Ok(node) if node.id == id => Some(node),
                    _ => known.filter(|p| !p.children.is_empty()),
                };
                if let Some(page) = page {
                    menu.pages.push(page);
                    menu.show_page(window, cx);
                } else if menu.pages.is_empty() {
                    window.remove_window();
                }
                menu.fetch = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn show_page(&self, window: &mut Window, cx: &mut App) {
        let rem = window.rem_size();
        let mut h: f32 = if self.pages.len() > 1 { 2.25 } else { 0.5 };
        let mut focus = &self.focus;
        if let Some(page) = self.pages.last() {
            for e in page.children.iter().filter(|e| e.visible) {
                h += if e.separator { 0.4 } else { 1.75 };
                if !e.separator && e.enabled {
                    focus = &self.first;
                }
            }
        }
        window.focus(focus, cx);
        let extent = size(rem * 14., rem * h.clamp(2., 24.));
        window.resize(
            window
                .display(cx)
                .map_or(extent, |d| extent.min(&d.bounds().size)),
        );
    }

    fn back(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.fetch.take().is_none() || self.pages.is_empty() {
            if self.pages.len() <= 1 {
                w.remove_window();
                return;
            }
            self.pages.pop();
        }
        self.show_page(w, cx);
        cx.notify();
    }

    fn activate(&mut self, id: i32, w: &mut Window, cx: &mut Context<Self>) {
        if !self.permit.is_current() || !self.target.live(&self.model.read(cx).tray) {
            w.remove_window();
            return;
        }
        if self.fetch.is_some() {
            return;
        }
        let Some(entry) = self
            .pages
            .last()
            .and_then(|p| p.children.iter().find(|e| e.id == id))
        else {
            return;
        };
        if !entry.visible || !entry.enabled || entry.separator {
            return;
        }
        if entry.submenu {
            self.load(id, Some(entry.clone()), w, cx);
        } else {
            let owner = self.target.owner.clone();
            let path = self.path.clone();
            let entry = entry.clone();
            let permit = self.permit.clone();
            let check = cx.background_executor().spawn(async move {
                tray::current_menu_row(&owner, &path, &entry, &|| permit.is_current())
            });
            self.fetch = Some(cx.spawn_in(w, async move |this, cx| {
                let current = check.await;
                let _ = this.update_in(cx, |menu, w, cx| {
                    if current
                        && menu.permit.is_current()
                        && menu.target.live(&menu.model.read(cx).tray)
                    {
                        let owner = menu.target.owner.clone();
                        let path = menu.path.clone();
                        run_permitted(cx, menu.permit.clone(), move |permit| {
                            tray::menu_event_if(&owner, &path, id, "clicked", &|| {
                                permit.is_current()
                            })
                        });
                    }
                    w.remove_window();
                });
            }));
        }
    }
}

impl Render for Menu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = self.colors;
        let mut menu = div()
            .id("tray-menu")
            .role(Role::Menu)
            .aria_label("Tray menu")
            .track_focus(&self.focus)
            .tab_stop(false)
            .size_full()
            .bg(colors.surface)
            .text_color(colors.text)
            .border_1()
            .border_color(colors.outline)
            .p_1()
            .flex()
            .flex_col()
            .text_size(gpui::rems(0.84))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, w, cx| {
                match event.keystroke.key.as_str() {
                    "left" | "backspace" => this.back(w, cx),
                    "up" => w.focus_prev(cx),
                    "down" => w.focus_next(cx),
                    "tab" if event.keystroke.modifiers.shift => w.focus_prev(cx),
                    "tab" => w.focus_next(cx),
                    _ => return,
                }
                cx.stop_propagation();
            }));
        let row = || {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .h(gpui::rems(1.75))
        };
        if self.pages.len() > 1 {
            menu = menu.child(
                row()
                    .id("back")
                    .role(Role::MenuItem)
                    .aria_label("Back")
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .focus_visible(move |s| s.bg(colors.raised))
                    .child("‹  Back")
                    .on_click(cx.listener(|this, _, w, cx| this.back(w, cx))),
            );
        }
        let mut list = div().id("menu-rows").overflow_y_scroll().flex_1().min_h_0();
        if self.fetch.is_some() {
            list = list.child(row().child("Loading…"));
        } else if let Some(page) = self.pages.last() {
            let mut first = true;
            for entry in page.children.iter().filter(|e| e.visible) {
                let id = entry.id;
                if entry.separator {
                    list = list.child(
                        div()
                            .id(("separator", id as u64))
                            .role(Role::Splitter)
                            .h(gpui::rems(0.4))
                            .flex()
                            .items_center()
                            .child(div().w_full().h(px(1.)).bg(colors.outline)),
                    );
                    continue;
                }
                let role = match entry.toggle {
                    Some(t) if t.radio => Role::MenuItemRadio,
                    Some(_) => Role::MenuItemCheckBox,
                    None => Role::MenuItem,
                };
                let item = row()
                    .id(("entry", id as u64))
                    .role(role)
                    .aria_label(entry.label.clone())
                    .when_some(entry.toggle, |s, t| {
                        let (state, mark) = match t.checked {
                            Some(true) if t.radio => (Toggled::True, "●"),
                            Some(true) => (Toggled::True, "✓"),
                            Some(false) => (Toggled::False, " "),
                            None => (Toggled::Mixed, "−"),
                        };
                        s.aria_toggled(state).child(mark)
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(entry.label.clone()),
                    )
                    .when(entry.submenu, |s| s.aria_expanded(false).child("›"));
                list = list.child(if entry.enabled {
                    item.focusable()
                        .when(std::mem::take(&mut first), |s| s.track_focus(&self.first))
                        .tab_stop(true)
                        .cursor_pointer()
                        .focus_visible(move |s| s.bg(colors.raised))
                        .hover(move |s| s.bg(colors.raised))
                        .when(entry.submenu, |s| {
                            s.on_key_down(cx.listener(move |this, e: &KeyDownEvent, w, cx| {
                                if e.keystroke.key == "right" {
                                    this.activate(id, w, cx);
                                    cx.stop_propagation();
                                }
                            }))
                        })
                        .on_click(cx.listener(move |this, _, w, cx| this.activate(id, w, cx)))
                } else {
                    item.a11y_synthetic_children(|tree| tree.parent_node().set_disabled())
                        .text_color(colors.muted)
                        .opacity(0.6)
                });
            }
        }
        menu.child(list)
    }
}
