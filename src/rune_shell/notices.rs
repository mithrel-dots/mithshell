//! Notification toasts, the island's notification pill and inhibition.

use std::time::Duration;

use anyhow::{Result, bail};
use async_channel::Sender;
use rune::El;
use serde_json::{Value, json};

use super::outputs::Output;
use crate::{
    config::{AppConfig, NotificationConfig},
    notifications::{NotificationCommand, NotificationEvent},
};

/// A notification shown as the island's own face, or above a fullscreen window.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PillNotice {
    pub overlay: bool,
}

impl PillNotice {
    pub fn element(&self, _rem: f32) -> El {
        rune::el()
    }
}

/// The pill shown on an output. A change must notify the model's observers.
pub(super) fn pill(_connector: &str) -> Option<PillNotice> {
    None
}

/// Whether notifications are inhibited and for how long, unless there is nothing to show.
pub(super) fn displayed_inhibition() -> Option<(bool, Option<Duration>)> {
    None
}

pub(super) struct Notices {
    commands: Sender<NotificationCommand>,
}

impl Notices {
    pub fn new(commands: Sender<NotificationCommand>) -> Self {
        Self { commands }
    }

    pub fn event(
        &mut self,
        _event: NotificationEvent,
        _outputs: &[(String, Output)],
        _config: &NotificationConfig,
    ) {
    }

    /// The outputs with an island, and whether a launcher is open there.
    pub fn sync(&mut self, _config: &AppConfig, _outputs: &[(String, Output, bool)]) {}

    pub fn reload(&mut self, _config: &AppConfig) {}

    pub fn command(&self, command: NotificationCommand) {
        let _ = self.commands.try_send(command);
    }

    /// Queued and shown notifications of an output.
    pub fn output_counts(&self, _connector: &str) -> (usize, usize) {
        (0, 0)
    }

    pub fn inhibit(&mut self, _duration_ms: Option<u64>) -> Result<String> {
        bail!("notifications are not ported yet")
    }

    pub fn status(&self) -> Value {
        json!(null)
    }
}
