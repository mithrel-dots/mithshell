//! The session lock: its policy, its surfaces and its recovery.

use anyhow::{Result, bail};
use async_channel::Receiver;
use serde_json::{Map, Value};

use crate::{
    config::AppConfig,
    state::{Palette, SystemSnapshot, WeatherState},
};

/// What the lock screen shows besides the login card.
pub(super) struct Presentation;

impl Presentation {
    pub fn new(
        _config: &AppConfig,
        _palette: &Palette,
        _system: &SystemSnapshot,
        _weather: Option<&WeatherState>,
    ) -> Self {
        Self
    }
}

pub(super) struct Locker;

impl Locker {
    pub fn start(_config: &AppConfig, _palette: &Palette) -> Self {
        Self
    }

    pub fn set_presentation(&mut self, _: Presentation) {}

    /// Lock the session. The receiver resolves once the compositor confirmed it.
    pub fn request_lock(&mut self) -> Result<Receiver<Result<(), String>>> {
        bail!("session locking is not ported yet")
    }

    /// The `lock` and `logind` fields of the status command.
    pub fn status(&self) -> Map<String, Value> {
        Map::new()
    }
}
