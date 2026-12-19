use rune::El;

use super::*;

/// The day grid, which keeps focus inside itself until Escape.
pub(super) const KEY: &str = "calendar";

impl Island {
    pub(super) fn calendar(&self, _me: &Me<Self>) -> Option<El> {
        None
    }
}
