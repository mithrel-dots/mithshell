//! Secondary actions of the selected result. Focus stays in the search field: `key_down` moves
//! the menu's cursor.

use rune::{Align, El, ScrollSpec, Side, TextEdit, Tx};

use super::{SearchView, row_key, session::Page, styles};
use crate::{
    rune_shell::{
        actions_blocked,
        styles::rgb,
        ui::{Me, State},
    },
    tarragon::{TarragonAction, TarragonResult},
};

const MENU: &str = "box.search-content popover.search-action-menu contents";
const ITEM: &str = "box.search-content popover.search-action-menu contents box.search-action-menu-list button.search-action-menu-item";
const KEY: &str = "search-actions";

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
    items: Vec<TarragonAction>,
    cursor: usize,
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
            .is_some_and(|row| alternatives(row).eq(&self.items))
    }
}

/// An empty menu.
pub(super) fn surface(u: f32) -> El {
    let menu = rune::col()
        .role("menu")
        .padding(5. * u)
        .radius(8. * u)
        .border(1., styles::Rgba::TRANSPARENT.into())
        // A press beside the items must not reach the backdrop.
        .on_background_press(|_: &mut State, _: &mut Tx| {});
    styles::apply(MENU, menu)
}

pub(super) fn item(label: &str, focused: bool, u: f32) -> El {
    let path = if focused {
        &format!("{ITEM}:focus-visible")
    } else {
        ITEM
    };
    let row = rune::row()
        .key(label.to_owned())
        .role("menuitem")
        .label(label)
        .w_full()
        .h(32. * u)
        .px(8. * u)
        .items_center()
        .radius(6. * u)
        .focusable(false)
        .hover_group()
        .cursor(rune::Cursor::Pointer);
    let color = |path: &str| styles::foreground(path, rgb(0xe6e0e9));
    styles::hover(path, row).child(
        rune::text(label.to_owned())
            .font(styles::font(ITEM, 12. * u))
            .color(color(path).into())
            .group_color(color(&format!("{ITEM}:hover")).into())
            .truncate(),
    )
}

/// `menu` above everything else: a press beside it only closes it.
pub(super) fn layer(menu: El, dismiss: impl Fn(&mut State, &mut Tx) + Clone + 'static) -> El {
    let cover = |el: El| el.absolute(0., 0.).w_full().h_full();
    let secondary = dismiss.clone();
    let backdrop = cover(rune::el())
        .key("backdrop")
        .a11y_hidden()
        .focusable(false)
        .on_press(dismiss)
        .on_secondary_press(move |state, _, tx| secondary(state, tx));
    cover(rune::el())
        .key("menu-layer")
        .child(backdrop)
        .child(menu)
}

impl SearchView {
    pub(super) fn open_actions(&mut self, tx: &mut Tx) {
        if actions_blocked() {
            return;
        }
        let page = &self.session.page;
        let Some(snapshot) = page.current() else {
            return;
        };
        let Some(row) = snapshot.list.get(page.selected) else {
            return;
        };
        let items: Vec<_> = alternatives(row).cloned().collect();
        if items.is_empty() {
            return;
        }
        self.menu = Some(ActionMenu {
            submission: snapshot.submission,
            query: snapshot.query_id.clone(),
            result: row.id.clone(),
            plugin: row.plugin.clone(),
            items,
            cursor: 0,
        });
        self.reveal_selected(tx);
    }

    pub(super) fn menu_step(&mut self, forward: bool, tx: &mut Tx) {
        let Some(menu) = &mut self.menu else { return };
        let len = menu.items.len();
        menu.cursor = (menu.cursor + if forward { 1 } else { len - 1 }) % len;
        tx.instant();
        tx.scroll_into_view_in(KEY, format!("action-{}", menu.cursor));
    }

    /// Run the pressed action, if the open menu has it, or the one under the menu's cursor.
    pub(super) fn choose_action(
        &mut self,
        pressed: Option<&TarragonAction>,
        edit: &mut TextEdit,
        tx: &mut Tx,
    ) {
        if actions_blocked() {
            return;
        }
        let Some(menu) = self.menu.take() else { return };
        self.focus = true;
        if let Some(result) = menu.target(&self.session.page) {
            let action = match pressed {
                Some(pressed) => menu.items.iter().find(|item| *item == pressed),
                None => menu.items.get(menu.cursor),
            };
            let Some(action) = action else { return };
            let change = self.session.execute(result, action, edit);
            self.apply(change, tx);
        }
    }

    pub(super) fn action_menu(&self, me: &Me<Self>) -> Option<El> {
        let menu = self.menu.as_ref()?;
        let page = &self.session.page;
        let row = row_key(page.current()?, menu.target(page)?);
        let u = self.rem / 16.;
        let items = menu.items.iter().enumerate().map(|(index, action)| {
            let label = if action.description.is_empty() {
                &action.name
            } else {
                &action.description
            };
            item(label, index == menu.cursor, u)
                .key(format!("action-{index}"))
                .on_press(me.on_edit({
                    let action = action.clone();
                    move |view, edit, tx| view.choose_action(Some(&action), edit, tx)
                }))
        });
        let surface = surface(u)
            .key(KEY)
            .label("Result actions")
            .w(208. * u)
            .scroll(ScrollSpec::default())
            .anchored_fit(row, Side::Bottom, Align::Center, 0.)
            .anchored_in(self.list_key())
            .anchored_margin(0.)
            .anchored_flip(false)
            .children(items);
        let me = me.clone();
        Some(layer(surface, move |state, tx| {
            me.on(|view, _| view.menu = None)(state, tx);
        }))
    }
}
