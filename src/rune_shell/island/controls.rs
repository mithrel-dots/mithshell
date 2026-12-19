//! Volume, brightness and workspace controls.

use rune::WheelEvent;

use super::*;

/// The volume the thumb follows: from the pointer until the set is sent,
/// then until the system's older echoes have passed.
pub(super) struct VolumeHold;

impl Island {
    pub(super) fn scroll_workspace(&mut self, _event: &WheelEvent) {}

    pub(super) fn scroll_volume(&mut self, _event: &WheelEvent) {}
}
