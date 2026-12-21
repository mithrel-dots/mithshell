//! When the preview pane is shown. Expanding waits for loaded content; collapsing is debounced.

use std::time::{Duration, Instant};

/// A selection without a preview must persist this long before the pane collapses.
pub(super) const COLLAPSE_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Previewable {
    Yes,
    No,
    /// Content is on its way; keep whatever is shown.
    Loading,
}

#[derive(Default)]
pub(super) struct Reveal {
    open: bool,
    collapse_at: Option<Instant>,
}

impl Reveal {
    pub fn open(&self) -> bool {
        self.open
    }

    pub fn collapse_at(&self) -> Option<Instant> {
        self.collapse_at
    }

    /// The new state when the pane flips.
    pub fn update(&mut self, now: Instant, content: Previewable) -> Option<bool> {
        match content {
            Previewable::Yes => {
                self.collapse_at = None;
                (!std::mem::replace(&mut self.open, true)).then_some(true)
            }
            Previewable::Loading => {
                self.collapse_at = None;
                None
            }
            Previewable::No if self.open => {
                let at = *self.collapse_at.get_or_insert(now + COLLAPSE_DELAY);
                if now < at {
                    return None;
                }
                self.collapse_at = None;
                self.open = false;
                Some(false)
            }
            Previewable::No => None,
        }
    }
}
