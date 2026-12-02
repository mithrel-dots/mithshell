use async_channel::{Receiver, Sender};

use crate::{state::TrayItem, tray};

pub(super) type TrayFactory = fn(Sender<Vec<TrayItem>>) -> tray::Listener;

pub(super) struct TrayRuntime {
    listener: Option<tray::Listener>,
    generation: u64,
    allowed: bool,
    factory: TrayFactory,
}

impl TrayRuntime {
    pub(super) fn new(allowed: bool, factory: TrayFactory) -> Self {
        Self {
            listener: None,
            generation: 0,
            allowed,
            factory,
        }
    }

    pub(super) fn configure(
        &mut self,
        enabled: bool,
        cached: &mut Vec<TrayItem>,
    ) -> Option<(u64, Receiver<Vec<TrayItem>>)> {
        let enabled = enabled && self.allowed;
        if !enabled {
            cached.clear();
        }
        if enabled == self.listener.is_some() {
            return None;
        }
        self.generation += 1;
        cached.clear();
        // The listener serializes replacement behind the old connection's cleanup, off the UI thread.
        self.listener.take();
        if !enabled {
            return None;
        }
        let (sender, receiver) = async_channel::unbounded();
        self.listener = Some((self.factory)(sender));
        Some((self.generation, receiver))
    }

    pub(super) fn accepts(&self, generation: u64) -> bool {
        self.listener.is_some() && self.generation == generation
    }
}
