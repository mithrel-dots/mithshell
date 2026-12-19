//! Ginkgo voice feedback in a screen corner.

use crate::config::AppConfig;

pub(super) struct Voice;

impl Voice {
    /// `None` when it is disabled.
    pub fn start(_config: &AppConfig, _no_globals: bool, _animations: bool) -> Option<Self> {
        None
    }

    pub fn set_locked(&mut self, _locked: bool) {}

    pub fn displays_changed(&mut self) {}
}
