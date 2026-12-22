//! Layer, keyboard and dismissal policy of the shell's surfaces.

mod osd;

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};

use glib::thread_guard::ThreadGuard;
use rune::{
    DisplayId, DisplayTarget, ExclusiveZone, Key, KeyEvent, KeyPolicy, Mods, OutsideArea,
    OverlayInput, OverlayOptions, OverlayPlacement, OverlaySpec, Tx, WaylandLayer,
};

use super::ui::{self, Me, State, Task, View};
pub(super) use osd::FullscreenOsd;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Role {
    #[default]
    Resting,
    /// Above windows, without keys: the island alongside a launcher or an expanded side module.
    Raised,
    /// An explicitly expanded side module.
    Popup,
    /// Dashboard, weather or search: Escape must work without a second click.
    Modal,
    /// A menu above any of the others.
    Menu,
}

impl Role {
    fn layer(self) -> WaylandLayer {
        if self == Self::Resting {
            WaylandLayer::Top
        } else {
            WaylandLayer::Overlay
        }
    }

    /// Holds the keyboard, and closes on Escape or a press elsewhere.
    fn dismissible(self) -> bool {
        self.priority().is_some()
    }

    /// Menus are innermost, then expanded circles, then modal peers.
    fn priority(self) -> Option<u8> {
        match self {
            Self::Resting | Self::Raised => None,
            Self::Modal => Some(0),
            Self::Popup => Some(1),
            Self::Menu => Some(2),
        }
    }
}

pub(super) trait Layered: View {
    /// Escape (`true`) or a press outside every surface of the shell closes this one.
    fn dismiss(&mut self, escape: bool, tx: &mut Tx);
}

/// A surface pinned to one output at `placement` (points from the output's top left), taking the
/// pointer only over elements marked `El::hit`.
pub(super) fn spec(
    namespace: &'static str,
    output: &DisplayId,
    placement: OverlayPlacement,
    size: (f32, f32),
) -> OverlaySpec<State> {
    ui::spec(namespace, size)
        .options(OverlayOptions {
            placement: Some(placement),
            display: DisplayTarget::Id(output.clone()),
            input: OverlayInput::Regions,
            ..Default::default()
        })
        .wayland_layer(WaylandLayer::Top)
        .exclusive_zone(ExclusiveZone::Ignore)
}

/// `spec` for a surface that changes role: it can take the keyboard and be dismissed.
pub(super) fn role_spec(
    namespace: &'static str,
    output: &DisplayId,
    placement: OverlayPlacement,
    size: (f32, f32),
) -> OverlaySpec<State> {
    let mut spec = spec(namespace, output, placement, size);
    spec.options.keys = KeyPolicy::Exclusive;
    // Presses on other surfaces of the shell go to them: the catcher stays below Overlay.
    spec.outside("mithshell-dismiss", |_, _, _| {
        dismiss(false);
    })
    .outside_all_outputs(true)
    .outside_layer(WaylandLayer::Top)
}

struct Action {
    priority: u8,
    dismiss: Box<dyn Fn(bool)>,
    /// Ask for the keyboard, or let go of it.
    keys: Box<dyn Fn(bool)>,
}

impl Drop for Action {
    /// Hyprland gives a surface the keyboard when it starts to ask for it, not when another one
    /// that had it closes. `Host::focused` made the surface below stop asking.
    fn drop(&mut self) {
        if let Some(action) = innermost() {
            (action.keys)(true);
        }
    }
}

thread_local! {
    static OPEN: RefCell<Vec<Weak<Action>>> = const { RefCell::new(Vec::new()) };
}

fn innermost() -> Option<Rc<Action>> {
    OPEN.with(|open| {
        let mut open = open.borrow_mut();
        open.retain(|action| action.strong_count() != 0);
        // max_by_key takes the last on ties.
        open.iter()
            .filter_map(Weak::upgrade)
            .max_by_key(|action| action.priority)
    })
}

/// Close the innermost open surface. Returns whether there was one.
pub(super) fn dismiss(escape: bool) -> bool {
    innermost().is_some_and(|action| {
        (action.dismiss)(escape);
        true
    })
}

pub(super) fn is_escape(event: &KeyEvent) -> bool {
    event.key == Key::Escape && event.mods == Mods::NONE
}

/// Applies a surface's role to its mapped layer. The surface itself never remounts.
pub(super) struct Host<V: 'static> {
    /// Set by `attach`, before the first frame.
    me: Option<Me<V>>,
    local: Role,
    active: Role,
    /// The layer to take with the first frame, until that frame is on screen.
    first: Rc<Cell<Option<WaylandLayer>>>,
    /// It should have the keyboard.
    keys: Rc<Cell<bool>>,
    /// Lets the keyboard go when no frame comes.
    release: Option<Task>,
    companions: Rc<Cell<usize>>,
    open: Option<Rc<Action>>,
}

impl<V> Default for Host<V> {
    fn default() -> Self {
        Self {
            me: None,
            local: Role::Resting,
            active: Role::Resting,
            first: Rc::default(),
            keys: Rc::default(),
            release: None,
            companions: Rc::default(),
            open: None,
        }
    }
}

impl<V: Layered> Host<V> {
    /// A role requested before this shows from the start.
    pub(super) fn attach(&mut self, me: &Me<V>) {
        self.me = Some(me.clone());
        self.reconcile();
        let start = self.active.layer();
        self.first.set(Some(start));
        let (first, surface) = (ThreadGuard::new(self.first.clone()), me.surface().clone());
        me.surface().after_presented(move |_, _, _| {
            if let Some(layer) = first.into_inner().take().filter(|layer| *layer != start) {
                surface.set_wayland_layer(layer);
            }
        });
    }

    pub(super) fn role(&self) -> Role {
        if self.companions.get() != 0 && self.local == Role::Resting {
            Role::Raised
        } else {
            self.local
        }
    }

    pub(super) fn request(&mut self, role: Role) {
        self.local = role;
        self.reconcile();
    }

    /// Apply the current role. Call it when a companion opened or closed.
    pub(super) fn reconcile(&mut self) {
        let role = self.role();
        let Some(me) = self.me.as_ref().filter(|_| role != self.active) else {
            return;
        };
        let surface = me.surface();
        // Hyprland ignores a change of layer between a surface's creation and its first frame.
        if self.first.get().is_some() {
            self.first.set(Some(role.layer()));
        } else if role.layer() != self.active.layer() {
            surface.set_wayland_layer(role.layer());
        }
        self.active = role;
        self.open = role.priority().map(|priority| {
            let (me, keys) = (me.clone(), me.surface().clone());
            let action = Rc::new(Action {
                priority,
                dismiss: Box::new(move |escape| me.send(move |view, tx| view.dismiss(escape, tx))),
                keys: Box::new(move |on| {
                    if on {
                        keys.request_keys()
                    } else {
                        keys.release_keys()
                    }
                }),
            });
            OPEN.with(|open| open.borrow_mut().push(Rc::downgrade(&action)));
            action
        });
        let had_keys = self.keys.replace(role.dismissible());
        if role.dismissible() {
            surface.request_keys();
            surface.set_outside(Some(OutsideArea::default()));
            return;
        }
        surface.set_outside(None);
        if had_keys {
            // If the pointer is over a surface that lets go of the keyboard, Hyprland returns to
            // the window that had it before, on whatever workspace. So show the closed shape first.
            let release = || {
                let (keys, handle) = (ThreadGuard::new(self.keys.clone()), surface.clone());
                move || {
                    if !keys.into_inner().get() {
                        handle.release_keys();
                    }
                }
            };
            let (shown, late) = (release(), release());
            surface.after_presented(move |_, _, _| shown());
            // Behind a fullscreen window the compositor never shows that frame.
            self.release = Some(me.after(Duration::from_millis(100), move |_, _| late()));
        }
    }

    /// The surface got the keyboard: those below it let go, so that they can ask for it again.
    pub(super) fn focused(&self) {
        let priority = self.active.priority();
        OPEN.with(|open| {
            for action in open.borrow().iter().filter_map(Weak::upgrade) {
                if Some(action.priority) < priority {
                    (action.keys)(false);
                }
            }
        });
    }

    /// Keeps this surface at least `Raised` for as long as the lease lives, whatever its page.
    pub(super) fn companion(&self, host: fn(&mut V) -> &mut Self) -> Companion {
        self.companions.set(self.companions.get() + 1);
        let companions = self.companions.clone();
        let me = self.me.clone();
        let reconcile = move || {
            if let Some(me) = &me {
                me.send(move |view, _| host(view).reconcile());
            }
        };
        reconcile();
        Companion(Box::new(move || {
            companions.set(companions.get() - 1);
            reconcile();
        }))
    }
}

/// Held by an independent launcher, a full circle or a menu while it needs the island above
/// windows.
pub(super) struct Companion(Box<dyn Fn()>);

impl Drop for Companion {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_open_panels_hold_the_keyboard_and_dismiss_innermost_first() {
        for (role, layer, dismissible) in [
            (Role::Resting, WaylandLayer::Top, false),
            (Role::Raised, WaylandLayer::Overlay, false),
            (Role::Popup, WaylandLayer::Overlay, true),
            (Role::Modal, WaylandLayer::Overlay, true),
            (Role::Menu, WaylandLayer::Overlay, true),
        ] {
            assert_eq!(role.layer(), layer);
            assert_eq!(role.dismissible(), dismissible);
        }
        assert!(Role::Menu.priority() > Role::Popup.priority());
        assert!(Role::Popup.priority() > Role::Modal.priority());
        let closed = Rc::new(RefCell::new(Vec::new()));
        let asked = Rc::new(RefCell::new(Vec::new()));
        let mut open: Vec<_> = [(0, "modal"), (2, "menu"), (1, "circle"), (0, "last modal")]
            .into_iter()
            .map(|(priority, name)| {
                let (closed, asked) = (closed.clone(), asked.clone());
                let action = Rc::new(Action {
                    priority,
                    dismiss: Box::new(move |_| closed.borrow_mut().push(name)),
                    keys: Box::new(move |_| asked.borrow_mut().push(name)),
                });
                OPEN.with(|open| open.borrow_mut().push(Rc::downgrade(&action)));
                (name, action)
            })
            .collect();
        while dismiss(true) {
            let last = *closed.borrow().last().unwrap();
            open.retain(|(name, _)| *name != last);
        }
        assert_eq!(*closed.borrow(), ["menu", "circle", "last modal", "modal"]);
        // Each hands the keyboard to the next.
        assert_eq!(*asked.borrow(), ["circle", "last modal", "modal"]);
    }
}
