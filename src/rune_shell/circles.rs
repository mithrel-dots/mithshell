//! The side modules left and right of the island.

use std::{cell::RefCell, rc::Rc};

use rune::El;
use serde_json::{Value, json};

use super::{
    ShellState,
    island::Island,
    kit::{Colors, Rect, Size},
    outputs::Output,
    tray_ui::TrayUi,
    ui::{Handle, Me},
};
use crate::config::AppConfig;

pub(super) struct Circles;

impl Circles {
    /// `None` when no module is configured. Changes reach the island through `owner`.
    pub fn new(
        _output: &Output,
        _monitor: &str,
        _tray_ui: &Rc<RefCell<TrayUi>>,
        _config: &AppConfig,
        _owner: &Me<Island>,
    ) -> Option<Self> {
        None
    }

    /// `central` is the resting pill in output coordinates.
    pub fn place(&mut self, _central: Rect, _output: Size, _scale: f32) {}

    pub fn select_media(&mut self, _service: Option<&str>) {}

    pub fn lock_changed(&mut self, _locked: bool) {}

    /// Whether a module is expanded in full and holds the keyboard.
    pub fn full_active(&self) -> bool {
        false
    }

    pub fn set_raised(&mut self, _raised: bool) {}

    pub fn set_hidden(&mut self, _hidden: bool) {}

    pub fn status(&self) -> Value {
        json!({})
    }
}

/// The configured modules, always expanded, for the overview's column.
pub(super) struct Expanded;

impl Expanded {
    pub fn new(_config: &AppConfig) -> Self {
        Self
    }

    /// Returns whether a module looks different.
    pub fn refresh(&mut self, _state: &ShellState, _service: Option<&str>) -> bool {
        false
    }

    /// Each module's body, `width` wide, for a card on `surface`.
    pub fn views(
        &self,
        _tray_ui: &Rc<RefCell<TrayUi>>,
        _surface: &Handle,
        _width: f32,
        _scale: f32,
        _colors: Colors,
    ) -> Vec<El> {
        Vec::new()
    }
}
