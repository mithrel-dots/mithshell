//! Placement and interaction rules shared by both circle presentations.

mod geometry;

pub(crate) use geometry::{CircleRequest, CircleSpec, Frame, Rect, Size, Visual, layout};

/// Logical offsets from the count's center, and icon sizes, for the radial tray preview.
pub(crate) fn compact_preview_layout(scale: f64, total: usize) -> Vec<(i32, i32, i32)> {
    if total == 0 {
        return Vec::new();
    }
    let diameter = (32.0 * scale).round().max(16.0);
    let mut size = (6.0 * scale).round().clamp(4.0, 8.0);
    let diagonal = size * std::f64::consts::SQRT_2 / 2.0;
    let outer = diameter / 2.0 - diagonal - 1.0;
    let inner = (10.0 * scale) / 2.0 + diagonal + 1.0;
    if inner > outer {
        size = 4.0;
    }
    let diagonal = size * std::f64::consts::SQRT_2 / 2.0;
    let radius = (diameter / 2.0 - diagonal - 1.0).max(0.0);
    if radius < (10.0 * scale) / 2.0 + diagonal + 1.0 {
        return Vec::new();
    }
    (0..total)
        .map(|index| {
            let angle = std::f64::consts::TAU * index as f64 / total as f64;
            (
                (angle.cos() * radius).round() as i32,
                (angle.sin() * radius).round() as i32,
                size.round() as i32,
            )
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Mode {
    #[default]
    Absent,
    Compact,
    HoverExpanded,
    FullExpanded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Content(bool),
    Pointer(bool),
    /// Aggregate all open menus, including nested DBusMenu popovers, before
    /// sending false. GTK pointer leaves during a menu grab must not collapse.
    Menu(bool),
    #[allow(dead_code)] // keyboard-focus pin; the GPUI shell has no focus source yet
    Focus(bool),
    OpenFull,
    /// Clears full/hover intent, but never overrides an active menu/focus pin.
    /// The integrator should close menus/release keyboard focus when dismissing.
    Dismiss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Revision(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    present: bool,
    hovered: bool,
    menu: bool,
    focus: bool,
    full: bool,
    supports_full: bool,
    revision: Revision,
}

impl State {
    pub(crate) fn new(supports_full: bool) -> Self {
        Self {
            present: false,
            hovered: false,
            menu: false,
            focus: false,
            full: false,
            supports_full,
            revision: Revision(0),
        }
    }

    pub(crate) fn mode(self) -> Mode {
        if !self.present {
            Mode::Absent
        } else if self.full {
            Mode::FullExpanded
        } else if self.hovered || self.menu || self.focus {
            Mode::HoverExpanded
        } else {
            Mode::Compact
        }
    }

    #[cfg(test)]
    pub(crate) fn revision(self) -> Revision {
        self.revision
    }

    /// Returns true for changes to intent/pins as well as effective mode. This
    /// invalidates work captured before dismissal, disappearance or re-entry.
    pub(crate) fn apply(&mut self, event: Event) -> bool {
        let old = *self;
        match event {
            Event::Content(present) => {
                // Content(true) is also the snapshot invalidation signal.  A
                // module can remain present while its widget tree/data is
                // replaced, so do not let an old frame callback survive that
                // snapshot boundary.
                let snapshot_refresh = present && self.present;
                self.present = present;
                if !present {
                    self.hovered = false;
                    self.menu = false;
                    self.focus = false;
                    self.full = false;
                }
                if snapshot_refresh {
                    self.revision.0 = self.revision.0.wrapping_add(1);
                    return true;
                }
            }
            _ if !self.present => return false,
            Event::Pointer(hovered) => self.hovered = hovered,
            Event::Menu(menu) => self.menu = menu,
            Event::Focus(focus) => self.focus = focus,
            Event::OpenFull => self.full = self.supports_full,
            Event::Dismiss => {
                self.full = false;
                self.hovered = false;
            }
        }
        if *self == old {
            return false;
        }
        self.revision.0 = self.revision.0.wrapping_add(1);
        true
    }

    #[cfg(test)]
    pub(crate) fn accepts(self, revision: Revision) -> bool {
        self.present && self.revision == revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_grab_and_focus_hold_expansion_until_both_are_released() {
        let mut state = State::new(false);
        for event in [
            Event::Content(true),
            Event::Pointer(true),
            Event::Menu(true),
            Event::Pointer(false),
            Event::Focus(true),
            Event::Menu(false),
        ] {
            state.apply(event);
        }
        assert_eq!(state.mode(), Mode::HoverExpanded);
        state.apply(Event::Dismiss);
        assert_eq!(state.mode(), Mode::HoverExpanded);
        state.apply(Event::Focus(false));
        assert_eq!(state.mode(), Mode::Compact);
        state.apply(Event::OpenFull);
        assert_eq!(state.mode(), Mode::Compact);
    }

    #[test]
    fn full_history_survives_pointer_leave_but_not_dismissal_or_empty_history() {
        let mut state = State::new(true);
        state.apply(Event::Content(true));
        state.apply(Event::Pointer(true));
        state.apply(Event::OpenFull);
        state.apply(Event::Pointer(false));
        assert_eq!(state.mode(), Mode::FullExpanded);
        state.apply(Event::Dismiss);
        assert_eq!(state.mode(), Mode::Compact);
        state.apply(Event::OpenFull);
        state.apply(Event::Menu(true));
        let old = state.revision();
        state.apply(Event::Content(false));
        assert_eq!(state.mode(), Mode::Absent);
        assert!(!state.accepts(old));
        state.apply(Event::Focus(true)); // stale focus from a removed child
        state.apply(Event::OpenFull);
        state.apply(Event::Content(true));
        assert_eq!(state.mode(), Mode::Compact);
        assert!(!state.accepts(old));
    }

    #[test]
    fn reversal_invalidates_in_flight_work_even_if_target_returns_to_same_mode() {
        let mut state = State::new(false);
        state.apply(Event::Content(true));
        state.apply(Event::Pointer(true));
        let old = state.revision();
        state.apply(Event::Pointer(false));
        state.apply(Event::Pointer(true));
        assert_eq!(state.mode(), Mode::HoverExpanded);
        assert!(!state.accepts(old));
        assert!(state.accepts(state.revision()));
    }

    #[test]
    fn repeated_present_content_invalidates_the_previous_snapshot() {
        let mut state = State::new(false);
        assert!(state.apply(Event::Content(true)));
        let old = state.revision();
        assert!(state.apply(Event::Content(true)));
        assert_eq!(state.mode(), Mode::Compact);
        assert!(!state.accepts(old));
        assert!(state.accepts(state.revision()));
    }
}
