//! One TarraGon session per launcher. Detaching changes only its host window.

mod history;
mod input;
mod menu;
mod pane;
mod preview;
mod session;

use std::{
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use async_channel::Sender;
use gpui::{
    AccessibleAction, AnyWindowHandle, App, Bounds, Context, DisplayId, Div, ElementId, Entity,
    EntityInputHandler, FocusHandle, IntoElement, KeyDownEvent, Modifiers, MouseButton, Render,
    Role, ScrollStrategy, Stateful, Task, TitlebarOptions, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowKind, WindowOptions, canvas,
    div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px, relative, rems, rgb, size, uniform_list,
};

use super::{
    Island,
    icons::Icon,
    island::{self, Colors},
    layers::{self, Dismissal, LayerHandle, LayerHost},
    styles,
};
use crate::config::{MotionConfig, ShellConfig};
use crate::motion::{Profile, Transition};
use crate::tarragon::{TarragonCommand, TarragonEvent};
use input::EntryLayout;
use pane::Reveal;
pub(super) use session::action_settled;
use session::{Change, Session};

const SEARCH: &str = "box.island-surface.search-content";

// Widths in rem-scaled px: the list keeps its width, the preview adds to it.
pub(super) const BASE_WIDTH: f32 = 832.;
pub(super) const WIDE_WIDTH: f32 = 1172.;
const LIST_WIDTH: f32 = BASE_WIDTH - 40.;
/// The list narrows to this while the preview is open, giving the pane over half the box.
const PREVIEW_LIST_WIDTH: f32 = 480.;

// GPUI's implicit AT click synthesizes pointer input at the center of a node.
// Dispatch to the named control even when the pointer is elsewhere.
fn on_activate(
    button: Stateful<Div>,
    cx: &Context<SearchView>,
    action: impl Fn(&mut SearchView, &mut Window, &mut Context<SearchView>) + Clone + 'static,
) -> Stateful<Div> {
    let accessible = action.clone();
    let view = cx.weak_entity();
    button
        .on_click(cx.listener(move |view, _, window, cx| {
            if !super::actions_blocked(cx) && view.window == Some(window.window_handle()) {
                action(view, window, cx);
            }
        }))
        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
            let _ = view.update(cx, |view, cx| {
                if !super::actions_blocked(cx) && view.window == Some(window.window_handle()) {
                    accessible(view, window, cx);
                }
            });
        })
}

/// A weak UI-thread handle; closing the last host drops its session and ends its queries.
pub(super) struct Launcher(WeakEntity<SearchView>);

impl Launcher {
    pub(super) fn open(
        cx: &mut App,
        display: DisplayId,
        island: Option<&LayerHandle<Island>>,
        sender: Sender<TarragonCommand>,
        config: &crate::config::AppConfig,
    ) -> Result<Self> {
        let shell = &config.shell;
        let output = cx
            .find_display(display)
            .context("launcher display disconnected")?;
        let available = output.bounds().size;
        let (rem, pill) = match island {
            Some(handle) => handle.get().update(cx, |island, window, _| {
                (window.rem_size(), island.central_bounds().size)
            })?,
            None => island::launcher_origin(
                config,
                output.connector_name().unwrap_or_default(),
                available,
            ),
        };
        let extent = size(rem * (WIDE_WIDTH / 16.), rem * (620. / 16.)).min(&available);
        let top = (available.height * 0.2)
            .min((available.height - extent.height - rem * (56. / 16.)).max(px(0.)))
            .round();
        let window = cx.open_window(
            WindowOptions {
                display_id: Some(display),
                window_bounds: Some(WindowBounds::centered(Some(display), extent, cx)),
                titlebar: None,
                window_background: WindowBackgroundAppearance::Transparent,
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "mithshell-search".into(),
                    layer: Layer::Overlay,
                    anchor: Anchor::TOP,
                    margin: Some((top, px(0.), px(0.), px(0.))),
                    exclusive_zone: Some(px(-1.)),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                window.set_rem_size(rem);
                let view = SearchView::new(window, cx, sender, Some(display), None, shell);
                let enabled = !cx.reduce_motion();
                view.update(cx, |view, _| {
                    view.grow = Some(Grow::open(shell, pill.min(&extent), enabled));
                });
                view
            },
        )?;
        if let Err(error) = window.update(cx, |view, window, cx| -> Result<()> {
            view.arm_dismissal(window, cx)?;
            view.companion = island.map(|handle| LayerHost::companion(handle, cx));
            cx.notify();
            Ok(())
        })? {
            let _ = window.update(cx, |_, window, cx| remove_host(window, cx));
            return Err(error);
        }
        Ok(Self(window.entity(cx)?.downgrade()))
    }

    /// The island holds and paints the entity until `on_unmount` restores its own content.
    pub(super) fn mount(
        window: &mut Window,
        cx: &mut App,
        sender: Sender<TarragonCommand>,
        shell: &ShellConfig,
        on_unmount: impl FnOnce(&mut Window, &mut App) + 'static,
        relayout: impl Fn(bool, &mut Window, &mut App) + 'static,
    ) -> (Self, Entity<SearchView>) {
        let display = window.display(cx).map(|d| d.id());
        let view = SearchView::new(
            window,
            cx,
            sender,
            display,
            Some(Box::new(on_unmount)),
            shell,
        );
        view.update(cx, |view, _| view.relayout = Some(Rc::new(relayout)));
        (Self(view.downgrade()), view)
    }

    fn update(
        &self,
        cx: &mut App,
        update: impl FnOnce(&mut SearchView, &mut Window, &mut Context<SearchView>),
    ) -> Option<()> {
        let view = self.0.upgrade()?;
        let host = view.read(cx).window?;
        host.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| update(view, window, cx))
        })
        .ok()
    }

    /// Shown and accepting input; a closing launcher is alive but not open.
    pub(super) fn is_open(&self, cx: &App) -> bool {
        self.0.upgrade().is_some_and(|view| {
            let view = view.read(cx);
            view.window.is_some() && !view.closing()
        })
    }

    /// Its surface still exists, possibly animating out, and `present` can revive it.
    pub(super) fn is_alive(&self, cx: &App) -> bool {
        self.0
            .upgrade()
            .is_some_and(|view| view.read(cx).window.is_some())
    }

    pub(super) fn present(&self, cx: &mut App) -> bool {
        self.update(cx, |view, window, cx| {
            view.reopen(window, cx);
            window.activate_window();
            window.focus(&view.focus, cx);
        })
        .is_some()
    }

    pub(super) fn is_detached(&self, cx: &App) -> bool {
        self.0.upgrade().is_some_and(|view| view.read(cx).detached)
    }

    pub(super) fn handle_event(&self, cx: &mut App, event: &TarragonEvent) {
        self.update(cx, |view, window, cx| {
            let selected = view.session.page.selected;
            let change = view.session.event(event);
            if selected != view.session.page.selected && change == Change::Redraw {
                view.session
                    .page
                    .scroll
                    .scroll_to_item(view.session.page.selected, ScrollStrategy::Nearest);
            }
            // IN_FLIGHT is process-wide, so another launcher's action settling changes our status line.
            let settled = matches!(
                event,
                TarragonEvent::Selection { .. } | TarragonEvent::Connection { .. }
            );
            if change == Change::None && settled {
                cx.notify();
            }
            view.apply(change, window, cx);
        });
    }

    /// Unmap at once; for shutdown, reload and output removal.
    pub(super) fn close(&self, cx: &mut App) {
        self.update(cx, SearchView::finish_close);
    }

    /// Animate out when enabled, then unmap.
    pub(super) fn dismiss(&self, cx: &mut App) {
        self.update(cx, SearchView::close);
    }
}

type Unmount = Box<dyn FnOnce(&mut Window, &mut App)>;

fn remove_host(window: &mut Window, cx: &mut App) {
    // Wayland keeps a closed parent's platform state while its child is open.
    // Retire the parent's accessibility nodes before destroying its surface.
    if window.is_a11y_active() {
        window.blur(cx);
        window.replace_root(cx, |_, _| gpui::EmptyView);
        window.draw(cx).clear(cx);
    }
    window.remove_window();
}

pub(super) struct SearchView {
    window: Option<AnyWindowHandle>,
    unmount: Option<Unmount>,
    detached: bool,
    outside: Option<Dismissal>,
    companion: Option<Entity<()>>,
    session: Session,
    preview: preview::Preview,
    menu: Option<menu::ActionMenu>,
    /// Where the search field's context menu is open.
    entry_menu: Option<gpui::Point<gpui::Pixels>>,
    focus: FocusHandle,
    scheduled: Option<Task<()>>,
    layout: Option<EntryLayout>,
    selecting: bool,
    /// Present only on the independent layer host.
    grow: Option<Grow>,
    reveal: Reveal,
    /// Preview pane fade; on the independent host it also drives the width.
    fade: Grow,
    collapse: Option<Task<()>>,
    /// The integrated island resizes itself when the pane opens or closes.
    #[allow(clippy::type_complexity)] // one-off callback field, an alias adds nothing
    relayout: Option<Rc<dyn Fn(bool, &mut Window, &mut App)>>,
}

impl SearchView {
    /// The island may replace its layer surface when it claims or releases the keyboard.
    pub(super) fn attach_island(
        &mut self,
        window: &mut Window,
        visible: bool,
        cx: &mut Context<Self>,
    ) {
        if self.detached || self.unmount.is_none() {
            return;
        }
        self.window = Some(window.window_handle());
        self.layout = None;
        self.selecting = false;
        if visible {
            window.focus(&self.focus, cx);
        }
    }

    fn new(
        window: &mut Window,
        cx: &mut App,
        sender: Sender<TarragonCommand>,
        display: Option<DisplayId>,
        unmount: Option<Unmount>,
        shell: &ShellConfig,
    ) -> Entity<Self> {
        let focus = cx.focus_handle().tab_index(1).tab_stop(true);
        let history = history::History::for_output(display, cx);
        window.focus(&focus, cx);
        cx.new(|cx| Self {
            window: Some(window.window_handle()),
            unmount,
            focus,
            detached: false,
            outside: None,
            companion: None,
            session: Session::new(sender, history)
                .with_action_gate(cx.default_global::<super::LauncherActions>().0.clone()),
            preview: preview::Preview::new(cx),
            menu: None,
            entry_menu: None,
            scheduled: None,
            layout: None,
            selecting: false,
            grow: None,
            reveal: Reveal::default(),
            fade: Grow::new(shell, Default::default()),
            collapse: None,
            relayout: None,
        })
    }

    fn closing(&self) -> bool {
        self.grow.as_ref().is_some_and(|grow| grow.closing)
    }

    fn arm_dismissal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<()> {
        let owner = gpui::WindowHandle::new(window.window_handle().window_id());
        self.outside = LayerHost::enroll(
            layers::Role::Modal,
            move || owner,
            cx,
            Self::before_escape,
            Self::close,
        )?;
        if let Some(dismissal) = &self.outside {
            dismissal.attach(window);
        }
        Ok(())
    }

    /// Reverse an unfinished close from the painted frame; nothing is remapped.
    fn reopen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(grow) = self.grow.as_mut().filter(|grow| grow.closing) else {
            return;
        };
        grow.retarget(1., Transition::LauncherOpen, !cx.reduce_motion());
        window.set_layer_role(Layer::Overlay, KeyboardInteractivity::Exclusive);
        window.set_input_region(None);
        if self.arm_dismissal(window, cx).is_err() {
            log::warn!("cannot restore launcher outside dismissal");
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(grow) = self.grow.as_mut() {
            if grow.closing {
                return;
            }
            grow.retarget(0., Transition::LauncherClose, !cx.reduce_motion());
            if grow.animating() {
                // The surface stays mapped until the animation ends but must not take input.
                self.outside = None;
                window.set_input_region(Some(&[]));
                window.set_layer_role(Layer::Overlay, KeyboardInteractivity::None);
                window.blur(cx);
                cx.notify();
                return;
            }
        }
        self.finish_close(window, cx);
    }

    fn finish_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scheduled = None;
        self.session.finish();
        self.window = None;
        self.outside = None;
        self.companion = None;
        if let Some(unmount) = self.unmount.take() {
            window.blur(cx);
            unmount(window, cx);
        } else {
            remove_host(window, cx);
        }
    }

    fn apply(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .menu
            .as_ref()
            .is_some_and(|m| !m.valid(&self.session.page))
        {
            self.hide_menu(window, cx);
        }
        match change {
            Change::None => return,
            Change::Close => {
                self.close(window, cx);
                return;
            }
            Change::Text => {
                window.focus(&self.focus, cx);
                window.notify_text_input_changed(&self.focus);
            }
            Change::Query => return self.schedule_query(window, cx),
            Change::Redraw => {}
        }
        cx.notify();
    }

    fn detach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.detached {
            return;
        }
        let Some(permit) = super::action_permit(cx) else {
            return;
        };
        let entity = cx.entity();
        // open_window draws synchronously: release the current view borrow before remounting it.
        window.defer(cx, move |old, cx| {
            if !permit.is_current() || entity.read(cx).window != Some(old.window_handle()) {
                return;
            }
            let display = old.display(cx);
            let id = display.as_ref().map(|d| d.id());
            let rem = old.rem_size();
            let extent = size(rem * (WIDE_WIDTH / 16.), rem * (620. / 16.));
            let extent = display.map_or(extent, |d| extent.min(&d.bounds().size));
            let options = WindowOptions {
                kind: WindowKind::Normal,
                display_id: id,
                window_bounds: Some(WindowBounds::centered(id, extent, cx)),
                app_id: Some("mithshell-launcher".into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Mithshell Launcher".into()),
                    ..Default::default()
                }),
                window_decorations: Some(WindowDecorations::Server),
                ..Default::default()
            };
            match cx.open_window(options, |new, cx| {
                new.set_rem_size(rem);
                entity.update(cx, |view, cx| {
                    view.detached = true;
                    view.grow = None;
                    view.window = Some(new.window_handle());
                    view.layout = None;
                    view.selecting = false;
                    new.focus(&view.focus, cx);
                });
                entity.clone()
            }) {
                Ok(regular) => {
                    let unmount = entity.update(cx, |view, _| {
                        view.outside = None;
                        view.companion = None;
                        view.unmount.take()
                    });
                    if let Some(unmount) = unmount {
                        old.blur(cx);
                        // The island callback drops its modal role before the activation request.
                        unmount(old, cx);
                    } else {
                        remove_host(old, cx);
                    }
                    let _ = regular.update(cx, |_, window, _| {
                        window.on_next_frame(move |window, _| {
                            if permit.is_current() {
                                window.activate_window();
                            }
                        });
                    });
                }
                Err(error) => entity.update(cx, |view, cx| {
                    view.session.page.message = Some(format!("Could not detach launcher: {error}"));
                    cx.notify();
                }),
            }
        });
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let change = self.session.back();
        self.apply(change, window, cx);
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let change = self.session.reload();
        self.apply(change, window, cx);
    }

    pub(super) fn has_escape_step(&self) -> bool {
        self.entry_menu.is_some()
            || self.menu.is_some()
            || (self.session.connected() && self.session.page.entry.marked.is_some())
            || self.session.has_parent()
    }

    pub(super) fn before_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.entry_menu.take().is_some() {
            cx.notify();
        } else if self.menu.is_some() {
            self.hide_menu(window, cx);
        } else if self.session.connected() && self.session.page.entry.marked.is_some() {
            self.replace_text_in_range(None, "", window, cx);
        } else if self.session.has_parent() {
            self.back(window, cx);
        } else {
            return false;
        }
        true
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if super::actions_blocked(cx)
            || self.window != Some(window.window_handle())
            || self.closing()
        {
            cx.stop_propagation();
            return;
        }
        let key = &event.keystroke;
        let plain = !key.modifiers.modified();
        if self.detached
            && (layers::is_escape(key)
                || (key.key == "escape" && (self.entry_menu.is_some() || self.menu.is_some())))
        {
            if !self.before_escape(window, cx) {
                self.close(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.entry_menu.take().is_some() {
            cx.notify();
        }
        if self.menu.is_some() {
            match key.key.as_str() {
                "up" | "down" | "tab" => self.menu_step(
                    key.key == "down" || (key.key == "tab" && !key.modifiers.shift),
                    window,
                    cx,
                ),
                // Focused menu buttons handle enter/space and accessibility activation.
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if self.preview.focus.is_focused(window)
            && self.session.connected()
            && let Some(text) = refocus_text(key)
        {
            window.focus(&self.focus, cx);
            if text.is_empty() {
                self.edit_key(key, window, cx);
            } else {
                self.replace_text_in_range(None, text, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        match key.key.as_str() {
            "up" | "down" if plain => {
                let page = &mut self.session.page;
                if let Some(snapshot) = &page.snapshot {
                    let step = if key.key == "up" { -1 } else { 1 };
                    page.selected = page
                        .selected
                        .saturating_add_signed(step)
                        .min(snapshot.list.len().saturating_sub(1));
                    page.scroll
                        .scroll_to_item(page.selected, ScrollStrategy::Nearest);
                    window.focus(&self.focus, cx);
                    cx.notify();
                }
            }
            "up" | "down"
                if key.modifiers == Modifiers::alt()
                    && self.session.connected()
                    && self.session.page.entry.marked.is_none() =>
            {
                if let Some(query) = self
                    .session
                    .history
                    .recall(key.key == "up", &self.session.page.entry.text)
                {
                    self.session.page.entry.set_text(&query);
                    self.schedule_query(window, cx);
                    window.focus(&self.focus, cx);
                }
            }
            "left" if key.modifiers == Modifiers::alt() => self.back(window, cx),
            "f5" if plain => self.reload(window, cx),
            "r" if key.modifiers == Modifiers::control() => self.reload(window, cx),
            "enter"
                if plain
                    && (self.focus.is_focused(window) || self.preview.focus.is_focused(window)) =>
            {
                if !event.is_held {
                    if self.session.page.entry.marked.is_some() {
                        self.unmark_text(window, cx);
                    } else {
                        let change = self.session.activate();
                        self.apply(change, window, cx);
                    }
                }
            }
            "enter" | "f10" if key.modifiers == Modifiers::shift() => self.open_actions(window, cx),
            "menu" if plain => self.open_actions(window, cx),
            "tab" if key.modifiers.is_subset_of(&Modifiers::shift()) => {
                if key.modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
            }
            "o" if key.modifiers == Modifiers::control_shift() => self.detach(window, cx),
            // Ctrl+C copies the text preview's selection unless the query field has its own.
            "c" if key.modifiers == Modifiers::control()
                && (self.session.page.entry.selection().is_empty()
                    || !self.focus.is_focused(window))
                && self.preview.selected_text().is_some() =>
            {
                if let Some(text) = self.preview.selected_text() {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                }
            }
            "a" if key.modifiers == Modifiers::control()
                && self.preview.focus.is_focused(window) =>
            {
                self.preview.select_all();
                cx.notify();
            }
            _ if self.session.connected()
                && self.focus.is_focused(window)
                && self.edit_key(key, window, cx) => {}
            // GPUI delivers printable text (including IME commits) to EntityInputHandler.
            _ => return,
        }
        cx.stop_propagation();
    }

    fn result_rows(
        &self,
        range: Range<usize>,
        cx: &Context<Self>,
    ) -> Vec<gpui::Stateful<gpui::Div>> {
        let Some(snapshot) = &self.session.page.snapshot else {
            return Vec::new();
        };
        range
            .filter_map(|index| {
                let row = snapshot.list.get(index)?;
                let label = if row.label.is_empty() {
                    &row.id
                } else {
                    &row.label
                };
                let source = if row.category.is_empty() {
                    &row.plugin
                } else {
                    &row.category
                };
                let shown = Rc::clone(snapshot);
                let selected = self.session.page.selected == index;
                let state = if selected { ":selected" } else { "" };
                let path = format!("{SEARCH} list.search-results row.search-result{state}");
                let context_row = Rc::clone(snapshot);
                let open_menu =
                    move |view: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                        if view
                            .session
                            .page
                            .snapshot
                            .as_ref()
                            .is_some_and(|s| Rc::ptr_eq(s, &context_row))
                        {
                            view.session.page.selected = index;
                            view.open_actions(window, cx);
                            cx.notify();
                        }
                    };
                let plugin_id = ElementId::from((
                    ElementId::from(snapshot.query_id.clone()),
                    row.plugin.clone(),
                ));
                Some(
                    div()
                        .id((plugin_id, row.id.clone()))
                        .role(Role::ListBoxOption)
                        .aria_label(label.clone())
                        .aria_description(row.description.clone())
                        .aria_selected(selected)
                        .aria_keyshortcuts("Enter Shift+Enter")
                        .aria_position_in_set(index + 1)
                        .aria_size_of_set(snapshot.list.len())
                        .flex()
                        .items_center()
                        .gap_3()
                        .w_full()
                        .h(rems(55. / 16.))
                        .px_3()
                        .rounded(rems(13. / 16.))
                        .cursor_pointer()
                        .map(|row| styles::apply(cx, &path, row))
                        .hover(|row| styles::apply(cx, &format!("{path}:hover"), row))
                        .child(styles::foreign(
                            cx,
                            Some(&row.icon),
                            Icon::Search,
                            &format!("{path} image.search-result-icon"),
                            px(22.),
                            styles::foreground(cx, &path, rgb(0xcac4d0)),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(styles::apply(
                                    cx,
                                    &format!("{path} label.search-result-title"),
                                    div().truncate().text_sm().child(label.clone()),
                                ))
                                .when(!row.description.is_empty(), |column| {
                                    column.child(
                                        div()
                                            .truncate()
                                            .text_size(rems(11. / 16.))
                                            .map(|d| {
                                                styles::apply(
                                                    cx,
                                                    &format!(
                                                        "{path} label.search-result-description"
                                                    ),
                                                    d,
                                                )
                                            })
                                            .child(row.description.clone()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .truncate()
                                .max_w(relative(0.33))
                                .text_size(rems(11. / 16.))
                                .map(|d| {
                                    styles::apply(
                                        cx,
                                        &format!("{path} label.search-result-plugin"),
                                        d,
                                    )
                                })
                                .child(source.clone()),
                        )
                        .on_mouse_down(MouseButton::Right, {
                            let select = open_menu.clone();
                            cx.listener(move |view, _, w, cx| select(view, w, cx))
                        })
                        .when(menu::alternatives(row).next().is_some(), |d| {
                            let view = cx.weak_entity();
                            d.on_a11y_action(AccessibleAction::ShowContextMenu, move |_, w, cx| {
                                let _ = view.update(cx, |view, cx| open_menu(view, w, cx));
                            })
                        })
                        .map(|d| {
                            on_activate(d, cx, move |view, window, cx| {
                                // A broadcast can replace or reorder the painted row before pointer-up.
                                if view
                                    .session
                                    .page
                                    .snapshot
                                    .as_ref()
                                    .is_some_and(|current| Rc::ptr_eq(current, &shown))
                                {
                                    window.focus(&view.focus, cx);
                                    view.session.page.selected = index;
                                    let change = view.session.activate();
                                    view.apply(change, window, cx);
                                    cx.notify();
                                }
                            })
                        }),
                )
            })
            .collect()
    }

    fn header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |cx: &mut Context<Self>,
                      label: &'static str,
                      tooltip: &'static str,
                      shortcut: &'static str,
                      icon,
                      order,
                      enabled: bool,
                      action: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            let class = match icon {
                Icon::Refresh => "button.close-button.search-reload-button",
                _ => "button.close-button",
            };
            let path = format!("{SEARCH} {class}");
            let tint = styles::foreground(cx, &path, rgb(0xcac4d0));
            div()
                .id(label)
                .role(Role::Button)
                .aria_label(label)
                .aria_keyshortcuts(shortcut)
                .tooltip(island::tip(tooltip, Colors::from(styles::palette(cx))))
                .flex_none()
                .size(rems(28. / 16.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .border_1()
                .map(|d| styles::apply(cx, &path, d))
                .child(styles::chrome(cx, icon, &path, "", px(16.), tint))
                .when(enabled, |d| {
                    d.tab_index(order)
                        .cursor_pointer()
                        .hover(|d| styles::apply(cx, &format!("{path}:hover"), d))
                        .focus_visible(|d| d.border_color(tint))
                        .map(|d| on_activate(d, cx, action))
                })
                .when(!enabled, |d| {
                    d.opacity(0.5)
                        .a11y_synthetic_children(|b| b.parent_node().set_disabled())
                })
        };
        div()
            .flex()
            .items_center()
            .gap(rems(9. / 16.))
            .child(button(
                cx,
                "Back to previous view",
                "Back to previous view",
                "Alt+Left",
                Icon::Back,
                0,
                self.session.has_parent(),
                Self::back,
            ))
            .children(
                self.session
                    .page
                    .title
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .map(|title| div().max_w(relative(0.33)).truncate().child(title.clone())),
            )
            .child(self.entry_field(window, cx))
            .child(button(
                cx,
                "Reload TarraGon configuration and plugins",
                "Reload TarraGon configuration and plugins",
                "F5 Control+R",
                Icon::Refresh,
                3,
                true,
                Self::reload,
            ))
            .when(!self.detached, |d| {
                d.child(button(
                    cx,
                    "Open as regular window",
                    "Open as regular window (Ctrl+Shift+O)",
                    "Control+Shift+O",
                    Icon::Expand,
                    4,
                    true,
                    Self::detach,
                ))
            })
    }
}

impl Render for SearchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // An outgoing island animation can still hold this entity after close or detach.
        if self.window != Some(window.window_handle()) {
            return div().id("retired-search").into_any_element();
        }
        let grow = self.grow.as_mut().map(|grow| {
            let animating = grow.step();
            if animating {
                window.request_animation_frame();
            } else if grow.closing {
                cx.defer_in(window, |view, window, cx| view.finish_close(window, cx));
            }
            (grow.level, grow.pill)
        });
        self.sync_preview(window, cx);
        self.sync_pane(window, cx);
        let pane_level = self.fade.level;
        let show_pane = self.reveal.open() || pane_level > 0.;
        let rem = window.rem_size();
        let count = self
            .session
            .page
            .snapshot
            .as_ref()
            .map_or(0, |s| s.list.len());
        let status = self.session.status();
        // Independent host: the surface stays full width and the box grows inside it.
        let content_width = rem * ((BASE_WIDTH + (WIDE_WIDTH - BASE_WIDTH) * pane_level) / 16.);
        let root = div()
            .id("tarragon-launcher")
            .tab_group()
            .role(Role::Dialog)
            .aria_label("TarraGon launcher")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .p_5()
            .gap(rems(10. / 16.))
            .border_1()
            .when(!self.detached, |root| root.rounded(rems(22. / 16.)))
            .map(|d| {
                let mut d = styles::apply(cx, SEARCH, d);
                // Hosts clip to rectangles; an outer shadow would show in the card's rounded corners.
                if let Some(shadows) = d.style().box_shadow.as_mut() {
                    shadows.retain(|shadow| shadow.inset);
                }
                d
            })
            .on_key_down(cx.listener(Self::key_down))
            .child(self.header(window, cx))
            .child(
                styles::apply(
                    cx,
                    &format!("{SEARCH} label.search-status"),
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .h(rems(19. / 16.))
                        .text_size(rems(11. / 16.)),
                )
                .child(
                    div()
                        .id("status")
                        .role(Role::Status)
                        .aria_label(status.clone())
                        .truncate()
                        .child(status),
                )
                .child(
                    div()
                        .id("history-hint")
                        .flex_none()
                        .tooltip(island::tip(
                            "Alt+↑: older query · Alt+↓: newer query or your draft",
                            Colors::from(styles::palette(cx)),
                        ))
                        .child("Alt+↑↓ History"),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .relative()
                    .child(
                        div()
                            .id("result-listbox")
                            .role(Role::ListBox)
                            .aria_label("Search results")
                            // The list narrows as the pane fades in so the preview gets the larger share.
                            .flex_none()
                            .w(rems(
                                (LIST_WIDTH - (LIST_WIDTH - PREVIEW_LIST_WIDTH) * pane_level) / 16.,
                            ))
                            .min_w_0()
                            .h_full()
                            .child(
                                uniform_list(
                                    "tarragon-results",
                                    count,
                                    cx.processor(|view, range, _, cx| view.result_rows(range, cx)),
                                )
                                .track_scroll(&self.session.page.scroll)
                                .map(|list| {
                                    styles::apply(
                                        cx,
                                        &format!("{SEARCH} list.search-results"),
                                        list,
                                    )
                                })
                                .size_full(),
                            ),
                    )
                    .when(show_pane, |row| {
                        row.child(
                            div()
                                // Fill to the header's right edge whatever the rem rounding or window size.
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .opacity(pane_level)
                                .child(self.preview_panel(cx)),
                        )
                    })
                    .children(self.action_menu(window, cx)),
            )
            .children(self.entry_menu(window, cx))
            .when(
                crate::latency::enabled() && self.session.page.snapshot.is_some(),
                |root| {
                    root.child(
                        canvas(
                            |_, _, _| crate::latency::mark_build(),
                            |_, (), _, _| crate::latency::mark_paint(),
                        )
                        .absolute(),
                    )
                },
            );
        let Some((level, pill)) = grow else {
            return root.into_any_element();
        };
        // Clip the full-size launcher to a box growing from the island pill, as GTK does.
        let view = window.viewport_size();
        let full = size(content_width.min(view.width), view.height);
        let shown = size(
            pill.width + (full.width - pill.width) * level,
            pill.height + (full.height - pill.height) * level,
        );
        let left = (view.width - shown.width) / 2.;
        if self.outside.is_some() {
            let region = Bounds::new(gpui::point(left, px(0.)), shown)
                .map(|pixel| px(pixel.to_i32() as f32));
            window.set_input_region_for_next_frame(vec![region]);
        }
        div()
            .size_full()
            .child(
                div()
                    .absolute()
                    .left(left)
                    .w(shown.width)
                    .h(shown.height)
                    .overflow_hidden()
                    .rounded(rems(22. / 16.))
                    .opacity(level)
                    .child(
                        root.absolute()
                            .left((shown.width - full.width) / 2.)
                            .w(full.width)
                            .h(full.height),
                    ),
            )
            .into_any_element()
    }
}

/// Independent-host open/close. `level` 0 is the island pill, 1 the full launcher; opacity follows it.
struct Grow {
    motion: Option<MotionConfig>,
    animation_ms: u32,
    pill: gpui::Size<gpui::Pixels>,
    level: f32,
    anim: Option<Tween>,
    closing: bool,
}

struct Tween {
    from: f32,
    to: f32,
    start: Instant,
    profile: Profile,
}

impl Tween {
    fn at(&self, elapsed: Duration) -> f32 {
        self.from + (self.to - self.from) * self.profile.progress(elapsed) as f32
    }
}

impl Grow {
    fn new(shell: &ShellConfig, pill: gpui::Size<gpui::Pixels>) -> Self {
        Self {
            motion: shell.motion,
            animation_ms: shell.animation_ms,
            pill,
            level: 0.,
            anim: None,
            closing: false,
        }
    }

    fn open(shell: &ShellConfig, pill: gpui::Size<gpui::Pixels>, enabled: bool) -> Self {
        let mut grow = Self::new(shell, pill);
        grow.retarget(1., Transition::LauncherOpen, enabled);
        grow
    }

    /// Start from the painted level so a reversal never jumps.
    fn retarget(&mut self, to: f32, transition: Transition, enabled: bool) {
        self.closing = to == 0.;
        self.anim = Some(Tween {
            from: self.level,
            to,
            start: Instant::now(),
            profile: transition.resolve(self.motion, enabled, self.animation_ms),
        });
        self.step();
    }

    fn animating(&self) -> bool {
        self.anim.is_some()
    }

    /// Advance to now; true while more frames are needed.
    fn step(&mut self) -> bool {
        if let Some(tween) = &self.anim {
            let elapsed = tween.start.elapsed();
            self.level = tween.at(elapsed);
            if tween.profile.is_complete(elapsed) {
                self.anim = None;
            }
        }
        self.anim.is_some()
    }
}

/// Keys typed while the preview has focus that belong to the query: Some(text) to insert,
/// Some("") for a deletion key.
fn refocus_text(key: &gpui::Keystroke) -> Option<&str> {
    let m = key.modifiers;
    if m.control || m.alt || m.platform || m.function {
        return None;
    }
    match key.key.as_str() {
        "backspace" | "delete" => Some(""),
        _ => key
            .key_char
            .as_deref()
            .filter(|c| !c.is_empty() && !c.contains(char::is_control)),
    }
}

#[cfg(test)]
mod tests;
