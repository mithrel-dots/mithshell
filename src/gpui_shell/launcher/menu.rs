use super::{SearchView, on_activate, session::Page, styles};
use crate::tarragon::{TarragonAction, TarragonResult};
use gpui::{
    Context, Div, FocusHandle, Role, ScrollHandle, Stateful, Window, div, prelude::*, px, rems,
};

pub(super) const MENU: &str = "box.search-content popover.search-action-menu contents";
pub(super) const ITEM: &str = "box.search-content popover.search-action-menu contents box.search-action-menu-list button.search-action-menu-item";

pub(super) fn alternatives(row: &TarragonResult) -> impl Iterator<Item = &TarragonAction> {
    let default = row.default_action();
    row.actions
        .iter()
        .filter(move |a| !a.name.is_empty() && Some(*a) != default)
}

pub(super) struct ActionMenu {
    submission: u64,
    query: String,
    result: String,
    plugin: String,
    items: Vec<(TarragonAction, FocusHandle)>,
    cursor: usize,
    scroll: ScrollHandle,
}

impl ActionMenu {
    fn target(&self, page: &Page) -> Option<usize> {
        let snapshot = page.current()?;
        if snapshot.submission != self.submission || snapshot.query_id != self.query {
            return None;
        }
        snapshot
            .list
            .iter()
            .position(|r| r.plugin == self.plugin && r.id == self.result)
    }

    pub fn valid(&self, page: &Page) -> bool {
        self.target(page)
            .filter(|&i| i == page.selected)
            .and_then(|i| page.current()?.list.get(i))
            .is_some_and(|row| alternatives(row).eq(self.items.iter().map(|(action, _)| action)))
    }
}

impl SearchView {
    pub(super) fn open_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if super::super::actions_blocked(cx) {
            return;
        }
        let page = &self.session.page;
        let Some(snapshot) = page.current() else {
            return;
        };
        let Some(row) = snapshot.list.get(page.selected) else {
            return;
        };
        let items: Vec<_> = alternatives(row)
            .map(|action| (action.clone(), cx.focus_handle()))
            .collect();
        let Some((_, handle)) = items.first() else {
            return;
        };
        window.focus(handle, cx);
        self.menu = Some(ActionMenu {
            submission: snapshot.submission,
            query: snapshot.query_id.clone(),
            result: row.id.clone(),
            plugin: row.plugin.clone(),
            items,
            cursor: 0,
            scroll: ScrollHandle::new(),
        });
        cx.notify();
    }

    pub(super) fn hide_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn menu_step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else { return };
        let len = menu.items.len();
        menu.cursor = if forward {
            (menu.cursor + 1) % len
        } else {
            (menu.cursor + len - 1) % len
        };
        menu.scroll.scroll_to_item(menu.cursor);
        window.focus(&menu.items[menu.cursor].1, cx);
        cx.notify();
    }

    fn choose_action(
        &mut self,
        action: &TarragonAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if super::super::actions_blocked(cx) {
            return;
        }
        let Some(menu) = self.menu.take() else { return };
        window.focus(&self.focus, cx);
        if let Some(index) = menu.target(&self.session.page) {
            let change = self.session.execute(index, action);
            self.apply(change, window, cx);
        }
        cx.notify();
    }

    pub(super) fn action_menu(&self, window: &Window, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let menu = self.menu.as_ref()?;
        let page = &self.session.page;
        let index = menu.target(page)?;
        let count = page.current()?.list.len();
        let scroll = page.scroll.0.borrow();
        let list = &scroll.base_handle;
        let item = scroll.last_item_size?.contents.height / count as f32;
        let top = list.offset().y + item * (index + 1) as f32;
        let rem = window.rem_size();
        let width = (rem * 13.).min(list.bounds().size.width);
        let height = (rem * (2. * menu.items.len() as f32 + 0.75)).min(list.bounds().size.height);
        Some(
            div()
                .id("search-actions")
                .absolute()
                .left((list.bounds().size.width - width) / 2.)
                .top(top.min(list.bounds().size.height - height).max(px(0.)))
                .w(width)
                .max_w_full()
                .max_h_full()
                .occlude()
                .overflow_y_scroll()
                .track_scroll(&menu.scroll)
                .role(Role::Menu)
                .aria_label("Result actions")
                .p(rems(5. / 16.))
                .rounded_lg()
                .shadow_lg()
                .border_1()
                .map(|d| styles::apply(cx, MENU, d))
                .on_mouse_down_out(cx.listener(|view, _, window, cx| {
                    view.hide_menu(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }))
                .children(menu.items.iter().enumerate().map(|(i, (action, focus))| {
                    let label = if action.description.is_empty() {
                        &action.name
                    } else {
                        &action.description
                    };
                    let action = action.clone();
                    div()
                        .id(("search-action", i))
                        .track_focus(focus)
                        .role(Role::MenuItem)
                        .aria_label(label.clone())
                        .h_8()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .px_2()
                        .text_xs()
                        .cursor_pointer()
                        .map(|d| styles::apply(cx, ITEM, d))
                        .focus(|d| styles::apply(cx, &format!("{ITEM}:focus-visible"), d))
                        .hover(|d| styles::apply(cx, &format!("{ITEM}:hover"), d))
                        .child(div().truncate().child(label.clone()))
                        .map(|d| {
                            on_activate(d, cx, move |view, window, cx| {
                                view.choose_action(&action, window, cx)
                            })
                        })
                })),
        )
    }
}
