//! TarraGon search, embedded in an island or on its own surface.

use async_channel::Sender;
use rune::{Cx, El, KeyEvent, TextEdit, Tx};

use super::{
    island::Island,
    outputs::Output,
    ui::{Me, State, Surface, View},
};
use crate::{
    config::{AppConfig, ShellConfig},
    tarragon::{TarragonCommand, TarragonEvent},
};

/// Unscaled width of the card, without and with its preview pane.
pub(super) const BASE_WIDTH: f32 = 832.;
pub(super) const WIDE_WIDTH: f32 = 1172.;

/// The search card. An island or a launcher's own surface shows it.
pub(super) struct SearchView;

impl View for SearchView {
    fn view(&self, _: &Me<Self>, _: &TextEdit, _: &mut Cx<State>) -> El {
        rune::el()
    }

    fn key(&mut self, _: &KeyEvent, _: &mut Tx) -> bool {
        false
    }
}

impl SearchView {
    /// The island put the card on screen: focus the entry on the next frame.
    pub fn shown(&mut self) {}

    /// Undo one step inside the launcher, such as a menu, before Escape closes it.
    pub fn before_escape(&mut self, _: &mut Tx) -> bool {
        false
    }
}

pub(super) struct Launcher;

impl Launcher {
    /// On its own surface, next to `island` if the output has one.
    pub fn open(
        _output: &Output,
        _monitor: &str,
        _island: Option<&Surface<Island>>,
        _commands: Sender<TarragonCommand>,
        _config: &AppConfig,
    ) -> Self {
        Self
    }

    /// Inside the island.
    pub fn mount(
        _island: &Surface<Island>,
        _commands: Sender<TarragonCommand>,
        _shell: &ShellConfig,
    ) -> Self {
        Self
    }

    pub fn is_open(&self) -> bool {
        false
    }

    /// Closing, but still on screen and able to reopen.
    pub fn is_alive(&self) -> bool {
        false
    }

    /// Focus an open launcher or revive a closing one. Returns whether there was one.
    pub fn present(&self) -> bool {
        false
    }

    pub fn is_detached(&self) -> bool {
        false
    }

    pub fn handle_event(&self, _: &TarragonEvent) {}

    /// Close at once.
    pub fn close(&self) {}

    /// Close with its animation.
    pub fn dismiss(&self) {}
}

pub(super) fn action_settled(_: &TarragonEvent) {}
