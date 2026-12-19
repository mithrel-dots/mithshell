//! Tray buttons for the dashboard, pill and circle. A menu is a surface of its own, placed at the
//! button that opened it.

use std::{cell::RefCell, rc::Rc};

use rune::El;

use super::{
    island::Island,
    kit::Colors,
    styles::Rgba,
    ui::{Handle, Me},
};
use crate::state::TrayItem;

/// One output's tray: at most one menu is open. The island and its circles share it.
pub(super) struct TrayUi;

impl TrayUi {
    pub fn new(_overview: bool) -> Self {
        Self
    }

    /// Tell `owner` through `Island::tray_changed` whenever a menu opens or closes.
    pub fn attach(&mut self, _owner: &Me<Island>) {}

    pub fn menu_open(&self) -> bool {
        false
    }

    pub fn menu_open_on(&self, _surface: &Handle) -> bool {
        false
    }

    /// Whether the open menu's button on the island's `surface` is gone.
    pub fn island_menu_retired(&self, _surface: &Handle, _remaining: &[TrayItem]) -> bool {
        false
    }

    pub fn dismiss(&mut self) {}

    /// One item's button on `surface`. `parent` is the CSS path of its container, if styled.
    pub fn button(
        _ui: &Rc<RefCell<Self>>,
        _surface: &Handle,
        _item: &TrayItem,
        _size: f32,
        _color: Rgba,
        _parent: Option<&str>,
    ) -> El {
        rune::row()
    }

    /// A row of buttons that scrolls sideways, with an indicator while it overflows.
    pub fn scroll(
        _key: &'static str,
        _buttons: impl IntoIterator<Item = El>,
        _scale: f32,
        _colors: Colors,
    ) -> El {
        rune::row()
    }
}
