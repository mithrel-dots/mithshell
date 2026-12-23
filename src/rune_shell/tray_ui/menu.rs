//! One item's DBusMenu. A submenu takes the place of its parent, with a way back.

use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

use async_channel::Receiver;
use rune::{
    Cx, El, Key, KeyEvent, KeyPolicy, OutsideArea, OutsideHoleFrame, OverlayPlacement, ScrollSpec,
    TextEdit, Tx, WaylandLayer,
};

use super::{Target, TrayUi};
use crate::{
    rune_shell::{
        icons,
        island::Island,
        kit::{Colors, Rect, Size, rect, run_permitted, size},
        layers::{self, Host, Layered, Role},
        styles,
        ui::{self, Me, State, Surface, Task, View},
    },
    state::{TrayIcon, TrayMenuItem},
    tarragon::ActionPermit,
    tray,
};

/// The key of the menu, which holds the keyboard focus.
const MENU: &str = "tray-menu";
const BACK: &str = "back";

pub(super) struct Menu {
    /// Set before the first frame.
    me: Option<Me<Self>>,
    ui: Weak<RefCell<TrayUi>>,
    host: Host<Self>,
    target: Target,
    permit: ActionPermit,
    path: String,
    /// The button that opened the menu, and its output.
    anchor: Rect,
    output: Size,
    rem: f32,
    /// The root, then each open submenu.
    pages: Vec<TrayMenuItem>,
    fetch: Option<Task>,
    watch: Option<Task>,
    /// A key opened the page, so focus shows.
    keys: bool,
}

impl Menu {
    pub(super) fn open(
        ui: &Rc<RefCell<TrayUi>>,
        island: &Island,
        target: &Target,
        anchor: Rect,
        permit: ActionPermit,
        keys: bool,
    ) -> Surface<Self> {
        let (display, output, rem) = island.screen();
        let place = placement(anchor, size(rem * 14., rem * 2.), output);
        let mut spec = layers::role_spec(
            "mithshell-tray-menu",
            display,
            overlay(place),
            extent(place),
        )
        // A press beside the menu only closes it, on the shell's other surfaces too.
        .outside_layer(WaylandLayer::Overlay)
        .outside_hole_frame(OutsideHoleFrame::Overlay);
        if ui.borrow().overview {
            // An open menu must not take the keyboard from the overview's CLI.
            spec.options.keys = KeyPolicy::None;
        }
        Surface::open(
            spec,
            Self {
                me: None,
                ui: Rc::downgrade(ui),
                host: Host::default(),
                target: target.clone(),
                permit,
                path: target.menu.clone().unwrap_or_default(),
                anchor,
                output,
                rem,
                pages: Vec::new(),
                fetch: None,
                watch: None,
                keys,
            },
        )
    }

    fn me(&self) -> &Me<Self> {
        self.me.as_ref().expect("the menu is attached")
    }

    fn close(&self) {
        let (tray, menu) = (self.ui.clone(), self.me().surface().clone());
        ui::defer(move |_, _| {
            if let Some(tray) = tray.upgrade() {
                tray.borrow_mut().close(&menu);
            }
        });
    }

    fn current(&self) -> bool {
        self.permit.is_current() && self.target.live(&ui::model().read().tray)
    }

    /// Open the page of row `id`. `known` is what its parent's page says about it.
    fn load(&mut self, id: i32, known: Option<TrayMenuItem>) {
        let (owner, path) = (self.target.owner.clone(), self.path.clone());
        let permit = self.permit.clone();
        let layout = ui::background(move || {
            tray::submenu_layout(&owner, &path, id, &|| permit.is_current())
        });
        self.fetch = Some(self.me().task(layout, move |menu, layout, tx| {
            menu.fetch = None;
            if !menu.current() {
                return menu.close();
            }
            let page = match layout {
                Some(Ok(page)) if page.id == id => Some(page),
                _ => known.filter(|page| !page.children.is_empty()),
            };
            if let Some(page) = page {
                menu.pages.push(page);
                menu.show_page(tx);
            } else if menu.pages.is_empty() {
                menu.close();
            }
        }));
    }

    /// Follow the application's changes to the menu while it is open.
    fn follow(&mut self, changes: Receiver<()>) {
        let (owner, path) = (self.target.owner.clone(), self.path.clone());
        let next = changes.clone();
        let tree = async move {
            next.recv().await.ok()?;
            ui::background(move || tray::menu_tree(&owner, &path)).await
        };
        self.watch = Some(self.me().task(tree, move |menu, tree, tx| {
            let Some(tree) = tree else { return };
            if let Ok(tree) = tree {
                let pages = menu.pages.iter();
                let pages: Vec<_> = pages
                    .map_while(|page| find(&tree, page.id))
                    .cloned()
                    .collect();
                let gone = pages.len() < menu.pages.len();
                if !pages.is_empty() {
                    menu.pages = pages;
                    if gone {
                        menu.show_page(tx);
                    } else {
                        menu.fit();
                    }
                }
            }
            menu.follow(changes);
        }));
    }

    fn show_page(&self, tx: &mut Tx) {
        self.fit();
        tx.focus(self.stops().next().unwrap_or(MENU.into()), self.keys);
    }

    /// The keys of the rows that take focus.
    fn stops(&self) -> impl Iterator<Item = String> {
        let rows = self.rows().filter(|row| !row.separator && row.enabled);
        rows.map(row_key)
    }

    /// Tab walks the rows as the arrows do. To Rune they are one stop.
    fn step(&self, back: bool, tx: &mut Tx) {
        let up = (self.pages.len() > 1).then(|| BACK.to_owned());
        let stops: Vec<_> = up.into_iter().chain(self.stops()).collect();
        let at = stops.iter().position(|key| tx.focus_within(key));
        let by = if back {
            stops.len().saturating_sub(1)
        } else {
            1
        };
        let next = at.map_or(0, |at| (at + by) % stops.len());
        if let Some(key) = stops.into_iter().nth(next) {
            tx.focus(key, true);
        }
    }

    fn rows(&self) -> impl Iterator<Item = &TrayMenuItem> {
        let rows = self.pages.last().map_or(&[][..], |page| &page.children);
        rows.iter().filter(|row| row.visible)
    }

    /// Size and place the surface for the rows of the open page.
    fn fit(&self) {
        let back = if self.pages.len() > 1 { 1.75 } else { 0. };
        let rows = self
            .rows()
            .map(|row| if row.separator { 0.4 } else { 1.75 });
        let height = (0.5 + back + rows.sum::<f32>()).clamp(2., 24.);
        let wanted = size(self.rem * 14., self.rem * height + 2.);
        let place = placement(self.anchor, wanted, self.output);
        let surface = self.me().surface();
        surface.resize(extent(place));
        surface.set_placement(Some(overlay(place)));
        surface.set_outside(Some(beside(place)));
    }

    /// Leave the open submenu, or the menu.
    fn back(&mut self, tx: &mut Tx) {
        self.keys = tx.by_keys();
        if self.fetch.take().is_none() || self.pages.is_empty() {
            if self.pages.len() <= 1 {
                return self.close();
            }
            self.pages.pop();
        }
        self.show_page(tx);
    }

    fn activate(&mut self, id: i32, tx: &mut Tx) {
        if !self.current() {
            return self.close();
        }
        if self.fetch.is_some() {
            return;
        }
        let Some(row) = self.rows().find(|row| row.id == id).cloned() else {
            return;
        };
        if !row.enabled || row.separator {
            return;
        }
        self.keys = tx.by_keys();
        if row.submenu {
            return self.load(id, Some(row));
        }
        let (owner, path) = (self.target.owner.clone(), self.path.clone());
        let permit = self.permit.clone();
        let check = ui::background(move || {
            tray::current_menu_row(&owner, &path, &row, &|| permit.is_current())
        });
        self.fetch = Some(self.me().task(check, move |menu, current, _| {
            if current == Some(true) && menu.current() {
                let (owner, path) = (menu.target.owner.clone(), menu.path.clone());
                run_permitted(menu.permit.clone(), move |permit| {
                    tray::menu_event_if(&owner, &path, id, "clicked", &|| permit.is_current())
                });
            }
            menu.close();
        }));
    }

    fn row(&self, me: &Me<Self>, entry: &TrayMenuItem, colors: Colors) -> El {
        let (id, rem) = (entry.id, self.rem);
        if entry.separator {
            let line = rune::el().w_full().h(1.).fill(colors.outline.into());
            let row = rune::row().role("separator").h(rem * 0.4).items_center();
            return row.child(line);
        }
        let color = if entry.enabled {
            colors.text
        } else {
            colors.muted
        };
        let text = |text: &str| styles::text("", text, rem * 0.84).color(color.into());
        let mut row = self.bar(&row_key(entry), &entry.label).role("menuitem");
        if let Some(toggle) = entry.toggle {
            row = row.role(if toggle.radio {
                "menuitemradio"
            } else {
                "menuitemcheckbox"
            });
            let mark = match toggle.checked {
                Some(true) if toggle.radio => "●",
                Some(true) => "✓",
                Some(false) => " ",
                None => "−",
            };
            row = match toggle.checked {
                Some(on) => row.checked(on),
                None => row.checked_mixed(),
            };
            // The label stays where it is while the application changes the mark.
            row = row.child(text(mark).w(rem * 0.84));
        }
        if entry.icon != TrayIcon::None {
            row = row.child(icons::menu(&entry.icon, rem, color).el().a11y_hidden());
        }
        row = row.child(text(&entry.label).truncate().grow(1.));
        if entry.submenu {
            row = row.expanded(false).child(text("›"));
        }
        if !entry.enabled {
            return row.disabled(true).opacity(0.6);
        }
        if entry.submenu {
            row = row.on_key(me.on_key(move |menu, event, tx| {
                let enter = event.key == Key::Right;
                if enter {
                    menu.activate(id, tx);
                }
                enter
            }));
        }
        pressable(row, colors).on_press(me.on(move |menu, tx| menu.activate(id, tx)))
    }

    /// A row without content.
    fn bar(&self, key: &str, label: &str) -> El {
        rune::row()
            .key(key)
            .label(label)
            .h(self.rem * 1.75)
            .px(self.rem * 0.5)
            .gap(self.rem * 0.5)
            .items_center()
    }
}

impl View for Menu {
    const OBSERVES_MODEL: bool = true;

    fn attached(&mut self, me: &Me<Self>) {
        self.me = Some(me.clone());
        self.host.request(Role::Menu);
        self.host.attach(me);
        self.follow(tray::watch_menu(&self.target.owner, &self.path));
        self.load(0, None);
        self.fit();
    }

    fn view(&self, me: &Me<Self>, _: &TextEdit, _: &mut Cx<State>) -> El {
        let colors = Colors::from(&*styles::palette());
        let text = |text: &str| styles::text("", text, self.rem * 0.84).color(colors.text.into());
        let mut menu = rune::col()
            .key(MENU)
            .role("menu")
            .label("Tray menu")
            .focus_group()
            .on_window_focus(me.on_with(|menu, focused: bool, _| {
                if focused {
                    menu.host.focused();
                }
            }))
            .w_full()
            .grow(1.)
            .hit()
            .fill(colors.surface.into())
            .border(1., colors.outline.into())
            .px(self.rem * 0.25 + 1.)
            .py(self.rem * 0.25 + 1.);
        if self.pages.len() > 1 {
            let back = self.bar(BACK, "Back").role("menuitem");
            let back = pressable(back, colors).child(text("‹  Back"));
            menu = menu.child(back.on_press(me.on(Self::back)));
        }
        let page = self.pages.last().map_or(0, |page| page.id);
        let list = rune::col()
            .key(format!("page-{page}"))
            .scroll(ScrollSpec::default())
            .grow(1.);
        let menu = menu.child(if self.fetch.is_some() {
            list.child(self.bar("loading", "Loading…").child(text("Loading…")))
        } else {
            list.children(self.rows().map(|entry| self.row(me, entry, colors)))
        });
        // The surface is a row taller, see `extent`.
        rune::col().w_full().h_full().pb(1.).child(menu)
    }

    fn key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        match event.key {
            Key::Left | Key::Backspace => self.back(tx),
            Key::Tab => self.step(event.mods.shift, tx),
            _ => return false,
        }
        true
    }

    fn model_changed(&mut self, _: &mut Tx) -> bool {
        if !self.current() {
            self.close();
        }
        false
    }
}

impl Layered for Menu {
    fn dismiss(&mut self, _: bool, _: &mut Tx) {
        self.close();
    }
}

fn pressable(row: El, colors: Colors) -> El {
    row.focusable(true)
        .press_on_return()
        .cursor(rune::Cursor::Pointer)
        .radius(0.)
        .hover_fill(colors.raised.into())
        .focus_fill(colors.raised.into())
        .no_focus_ring()
}

fn row_key(entry: &TrayMenuItem) -> String {
    format!("row-{}", entry.id)
}

fn find(node: &TrayMenuItem, id: i32) -> Option<&TrayMenuItem> {
    if node.id == id {
        return Some(node);
    }
    node.children.iter().find_map(|child| find(child, id))
}

/// Below the button and level with its left edge. Where that would leave the output, on the
/// button's other side, and at least inside the output.
fn placement(anchor: Rect, menu: Size, output: Size) -> Rect {
    let axis = |start: f32, other: f32, extent: f32, room: f32| {
        let end = other - extent;
        let start = if start + extent > room && end >= 0. {
            end
        } else {
            start
        };
        start.min(room - extent).max(0.).round()
    };
    let width = menu.width.min(output.width).round();
    let height = menu.height.min(output.height).round();
    rect(
        axis(anchor.x, anchor.x + anchor.width, width, output.width),
        axis(anchor.y + anchor.height, anchor.y, height, output.height),
        width,
        height,
    )
}

/// The surface of a menu at `place`. It ends in a transparent row: Hyprland stretches the last one
/// while it animates a shorter surface.
fn extent(place: Rect) -> (f32, f32) {
    (place.width, place.height + 1.)
}

fn overlay(place: Rect) -> OverlayPlacement {
    OverlayPlacement::Rect {
        x: place.x,
        y: place.y,
        width: place.width,
        height: place.height,
    }
}

/// Everything but the menu at `place`, in its own coordinates.
fn beside(place: Rect) -> OutsideArea {
    OutsideArea {
        holes: vec![[0., 0., place.width, place.height]],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_flips_and_slides_to_stay_on_the_output() {
        let output = size(1000., 600.);
        let menu = size(200., 300.);
        let at = |x, y| {
            let place = placement(rect(x, y, 20., 20.), menu, output);
            (place.x, place.y)
        };
        assert_eq!(at(100., 10.), (100., 30.));
        // Past the right edge it ends where the button does, and near the bottom it goes above.
        assert_eq!(at(970., 550.), (790., 250.));
        // Neither side has room.
        assert_eq!(at(100., 290.), (100., 300.));
        let tall = placement(rect(-5., 10., 20., 20.), size(200., 900.), output);
        assert_eq!(tall, rect(0., 0., 200., 600.));
    }
}
