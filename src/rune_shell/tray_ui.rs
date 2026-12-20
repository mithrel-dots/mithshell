//! Tray buttons for the dashboard, pill and circle. A menu is a surface of its own, placed at the
//! button that opened it.
mod menu;

use std::{
    cell::{Cell, RefCell},
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
};

use glib::variant::ToVariant;
use rune::{Cursor, El, Key, KeyEvent, Live, PointerPress, ScrollPos, Tx, WheelEvent};

use super::{
    icons,
    island::Island,
    kit::{Colors, rect, run_permitted},
    styles::{self, Rgba},
    ui::{self, Handle, Me, State, Surface},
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
    fn from(item: &TrayItem) -> Self {
        Self {
            key: item.key.clone(),
            owner: item.service.clone(),
            path: item.object_path.clone(),
            id: item.id.clone(),
            menu: item.menu_path.clone(),
            menu_only: item.item_is_menu,
        }
    }
}

impl Target {
    fn live(&self, items: &[TrayItem]) -> bool {
        items.iter().any(|item| *self == Self::from(item))
    }

    /// A press on a disappearing registration must not become a release on the replacement
    /// button at the same position, so a button's identity is all of its target.
    fn button(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        format!("tray-item-{:016x}", hasher.finish())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    Primary,
    Secondary,
    Context,
    Scroll(i32, bool),
}

/// The wheel's turn along its dominant axis, and whether that is the horizontal one. Three lines
/// a notch, or points.
fn turn(event: &WheelEvent) -> (f32, bool) {
    let (x, y) = match (event.ticks_x, event.ticks) {
        (None, None) => (event.dx, event.dy),
        (x, y) => (x.unwrap_or_default() * 3., y.unwrap_or_default() * 3.),
    };
    let horizontal = x.abs() > y.abs();
    (if horizontal { x } else { y }, horizontal)
}

fn scroll_delta(event: &WheelEvent) -> Option<Gesture> {
    // GTK forwards ten SNI units per notch in the wheel's direction, opposite to the content's.
    let (axis, horizontal) = turn(event);
    let amount = (axis * (-10. / 3.)).round() as i32;
    (amount != 0).then_some(Gesture::Scroll(amount, horizontal))
}

/// Where the wheel takes a row that overflows: a third of what shows for each notch.
fn scrolled(at: &ScrollPos, event: &WheelEvent) -> f32 {
    let (axis, _) = turn(event);
    let step = if event.precise {
        axis
    } else {
        at.viewport[0].max(96.) * (axis / 9.)
    };
    (at.offset[0] - step).clamp(0., at.max[0])
}

/// One output's tray: at most one menu is open. The island and its circles share it.
pub(super) struct TrayUi {
    overview: bool,
    owner: Option<Me<Island>>,
    open: Option<OpenMenu>,
}

struct OpenMenu {
    target: Target,
    parent: Handle,
    surface: Surface<Menu>,
}

impl TrayUi {
    pub fn new(overview: bool) -> Self {
        Self {
            overview,
            owner: None,
            open: None,
        }
    }

    /// Tell `owner` through `Island::tray_changed` whenever a menu opens or closes.
    pub fn attach(&mut self, owner: &Me<Island>) {
        self.owner = Some(owner.clone());
    }

    pub fn menu_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn menu_open_on(&self, surface: &Handle) -> bool {
        self.open
            .as_ref()
            .is_some_and(|menu| ui::same_surface(&menu.parent, surface))
    }

    /// Whether the open menu's button on the island's `surface` is gone.
    pub fn island_menu_retired(&self, surface: &Handle, remaining: &[TrayItem]) -> bool {
        self.menu_open_on(surface)
            && self
                .open
                .as_ref()
                .is_some_and(|menu| !menu.target.live(remaining))
    }

    pub fn dismiss(&mut self) {
        if self.open.take().is_some()
            && let Some(owner) = &self.owner
        {
            owner.send(|island, _| island.tray_changed());
        }
    }

    /// `menu` closes itself, unless another one took its place already.
    pub fn close(&mut self, menu: &Handle) {
        let open = self.open.as_ref();
        if open.is_some_and(|open| ui::same_surface(open.surface.handle(), menu)) {
            self.dismiss();
        }
    }

    /// `button` is the pressed button's key on `surface`.
    fn dispatch(
        ui: &Rc<RefCell<Self>>,
        surface: &Handle,
        button: &str,
        target: &Target,
        gesture: Gesture,
        tx: &mut Tx,
    ) {
        let Some(permit) = super::action_permit() else {
            return;
        };
        if !target.live(&ui::model().read().tray) {
            return;
        }
        if (gesture == Gesture::Context || (gesture == Gesture::Primary && target.menu_only))
            && target.menu.is_some()
        {
            let (ui, surface, target) = (ui.clone(), surface.clone(), target.clone());
            let keys = tx.by_keys();
            tx.read_presented(button, move |state: &mut State, button, _| {
                let Some(([x, y, width, height], _)) = button else {
                    return;
                };
                let (left, top) = state.origin();
                let anchor = rect(left + x, top + y, width, height);
                let Some(owner) = ui.borrow().owner.clone() else {
                    return;
                };
                owner.send(move |island, _| {
                    let menu = Menu::open(&ui, island, &target, anchor, permit, keys);
                    // This closes the menu that was open.
                    ui.borrow_mut().open = Some(OpenMenu {
                        target,
                        parent: surface,
                        surface: menu,
                    });
                    island.tray_changed();
                });
            });
            return;
        }
        let service = target.owner.clone();
        let path = target.path.clone();
        run_permitted(permit, move |permit| {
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

    /// One item's button on `surface`. `parent` is the CSS path of its container, if styled.
    pub fn button(
        ui: &Rc<RefCell<Self>>,
        surface: &Handle,
        item: &TrayItem,
        size: f32,
        color: Rgba,
        parent: Option<&str>,
    ) -> El {
        let target = Rc::new(Target::from(item));
        let key = target.button();
        let send = {
            let (ui, surface, key) = (ui.clone(), surface.clone(), key.clone());
            let target = target.clone();
            move |gesture, tx: &mut Tx| {
                Self::dispatch(&ui, &surface, &key, &target, gesture, tx);
            }
        };
        let label = [&item.title, &item.id, &item.service]
            .into_iter()
            .find(|name| !name.is_empty())
            .cloned()
            .unwrap_or_default();
        let attention = item.status == TrayStatus::NeedsAttention;
        let mut button = rune::row()
            .key(key.clone())
            .role("button")
            .label(label)
            .shortcut_hint("Enter Shift+Enter Shift+F10 ArrowUp ArrowDown ArrowLeft ArrowRight")
            .focusable(true)
            .focus_ring(1., -1., color.into())
            .cursor(Cursor::Pointer)
            .size(size + 8., size + 8.)
            .radius(size * 0.375)
            .center();
        if attention {
            button = button.border(1., color.into());
        }
        button = if let Some(parent) = parent {
            let class = if attention { ".needs-attention" } else { "" };
            let path = format!("{parent} button.tray-icon{class}");
            let color = styles::foreground(&path, color);
            styles::hover(&path, button)
                .child(styles::tray(item, &format!("{path} image"), size, color).el())
        } else {
            button
                .hover_fill(color.alpha(0.15).into())
                .child(icons::tray(item, size, color).el())
        };
        if let Some(text) = &item.tooltip {
            button = button.help(text.as_str()).description(text.as_str());
        }
        let primary = send.clone();
        button = button
            .on_press(move |_: &mut State, tx: &mut Tx| primary(Gesture::Primary, tx))
            .press_on_return();
        if target.menu_only && target.menu.is_some() {
            button = button.press_on_down();
        }
        // The Menu key and Shift+F10 are a secondary press too.
        let context = send.clone();
        let middle = send.clone();
        let keyboard = send.clone();
        let wheel = send.clone();
        for (id, label, gesture) in [
            ("scroll-up", "Scroll up", Gesture::Scroll(-10, false)),
            ("scroll-down", "Scroll down", Gesture::Scroll(10, false)),
            ("scroll-left", "Scroll left", Gesture::Scroll(-10, true)),
            ("scroll-right", "Scroll right", Gesture::Scroll(10, true)),
        ] {
            let send = send.clone();
            button = button.a11y_action(id, label, move |_: &mut State, tx| send(gesture, tx));
        }
        button
            .on_secondary_press(move |_: &mut State, _: PointerPress, tx| {
                context(Gesture::Context, tx);
            })
            .on_middle_press(move |_: &mut State, tx: &mut Tx| middle(Gesture::Secondary, tx))
            .on_key(move |_: &mut State, event: &KeyEvent, tx| {
                let gesture = match event.key {
                    Key::Enter if event.mods.shift => Gesture::Secondary,
                    Key::Up => Gesture::Scroll(-10, false),
                    Key::Down => Gesture::Scroll(10, false),
                    Key::Left => Gesture::Scroll(-10, true),
                    Key::Right => Gesture::Scroll(10, true),
                    _ => return false,
                };
                keyboard(gesture, tx);
                true
            })
            .on_wheel(move |_: &mut State, event: WheelEvent, tx| {
                // A row that overflows gets the wheel before its items do.
                let (key, wheel) = (key.clone(), wheel.clone());
                tx.read_scroll_offset(key.clone(), move |_: &mut State, at, tx| {
                    match at.filter(|at| at.max[0] > 0.) {
                        Some(at) => tx.scroll_to_x(key, scrolled(&at, &event)),
                        None => {
                            if let Some(gesture) = scroll_delta(&event) {
                                wheel(gesture, tx);
                            }
                        }
                    }
                });
                tx.live_only();
                true
            })
    }

    /// A row of buttons that scrolls sideways, with an indicator while it overflows.
    pub fn scroll(
        key: &'static str,
        buttons: impl IntoIterator<Item = El>,
        scale: f32,
        colors: Colors,
    ) -> El {
        // Set as the row is laid out, so a resize moves the thumb in the same frame.
        let (track, thumb) = (Live::new([0.; 4]), Live::new([0.; 4]));
        let overflow = Rc::new(Cell::new(None));
        let row = rune::row()
            .key(key)
            .gap(3. * scale)
            .items_center()
            .scroll_x()
            .shrink()
            .children(buttons)
            .on_wheel({
                let overflow = overflow.clone();
                move |_: &mut State, event: WheelEvent, tx| {
                    let at = overflow.get();
                    if let Some(at) = &at {
                        tx.scroll_to_x(key, scrolled(at, &event));
                    }
                    tx.live_only();
                    at.is_some()
                }
            })
            .on_scroll_offset({
                let (track, thumb) = (track.clone(), thumb.clone());
                move |at| {
                    overflow.set((at.max[0] > 0.).then_some(at));
                    let (whole, part) = indicator(&at, scale);
                    track.set(whole);
                    thumb.set(part);
                }
            });
        let bar = |rect, color: Rgba| {
            rune::el()
                .absolute(0., 0.)
                .live_rect(rect)
                .radius(scale)
                .fill(color.into())
                .a11y_hidden()
        };
        rune::row()
            .child(row)
            .child(bar(&track, colors.outline))
            .child(bar(&thumb, colors.primary))
    }
}

/// The track and thumb below a row, empty while all of it shows.
fn indicator(at: &ScrollPos, scale: f32) -> ([f32; 4], [f32; 4]) {
    let ([viewport, height], max) = (at.viewport, at.max[0]);
    let inset = 8. * scale;
    let width = viewport - 2. * inset;
    if max <= 0. || width <= 0. {
        return Default::default();
    }
    let thumb = (width * viewport / (viewport + max))
        .max(6. * scale)
        .min(width);
    let offset = (width - thumb) * (at.offset[0] / max).clamp(0., 1.);
    let y = height - 3. * scale;
    (
        [inset, y, width, 2. * scale],
        [inset + offset, y, thumb, 2. * scale],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notches(x: f32, y: f32) -> WheelEvent {
        // Rune also gives a notch its own length in points.
        let mut event = WheelEvent::new(x * 120., y * 120.);
        (event.ticks_x, event.ticks) = (Some(x), Some(y));
        event
    }

    fn points(x: f32, y: f32) -> WheelEvent {
        let mut event = WheelEvent::new(x, y);
        event.precise = true;
        event
    }

    #[test]
    fn wheel_uses_dominant_axis_and_gtk_direction() {
        let scroll = |event| scroll_delta(&event);
        assert_eq!(scroll(notches(-1., 0.)), Some(Gesture::Scroll(10, true)));
        assert_eq!(scroll(notches(1., 1.)), Some(Gesture::Scroll(-10, false)));
        assert_eq!(scroll(points(1., -3.)), Some(Gesture::Scroll(10, false)));
        assert_eq!(scroll(points(0., 0.)), None);
    }

    #[test]
    fn overflowing_row_scrolls_by_thirds_and_shows_where_it_is() {
        let mut at = ScrollPos::default();
        at.viewport = [120., 30.];
        assert_eq!(indicator(&at, 1.), Default::default());
        at.max = [120., 0.];
        assert_eq!(scrolled(&at, &notches(0., -1.)), 40.);
        assert_eq!(scrolled(&at, &notches(0., 1.)), 0.);
        assert_eq!(scrolled(&at, &points(-7., 2.)), 7.);
        at.offset = [120., 0.];
        assert_eq!(scrolled(&at, &notches(-1., 0.)), 120.);
        let (track, thumb) = indicator(&at, 1.);
        assert_eq!(track, [8., 27., 104., 2.]);
        assert_eq!(thumb, [60., 27., 52., 2.]);
    }
}
