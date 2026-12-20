//! One passive Ginkgo layer surface, mapped only while the shared voice state has something to
//! show. Ginkgo, not the shell, owns capture and note storage.
mod bubble;

use std::collections::HashMap;

use rune::DisplayId;

use super::{
    outputs::Output,
    routing,
    ui::{self, Surface},
};
use crate::{
    config::{AppConfig, VoiceConfig},
    ipc::MonitorTarget,
    motion::Profile,
    voice::{SharedState, profiles, socket_path, subscribe},
};
use bubble::Bubble;

/// Lives as long as the daemon: voice reads its settings once at startup.
pub(super) struct Voice {
    config: VoiceConfig,
    motion: (Profile, Profile),
    state: SharedState,
    bubble: Option<(DisplayId, Surface<Bubble>)>,
    /// Unmaps the bubble after its exit, even when the compositor sends no more frames.
    closing: Option<ui::Task>,
    locked: bool,
    _listener: ui::Task,
}

impl Voice {
    /// `None` when it is disabled.
    pub fn start(config: &AppConfig, no_globals: bool, animations: bool) -> Option<Self> {
        if no_globals || !config.voice.enabled {
            return None;
        }
        let (state, changes) = subscribe(socket_path());
        Some(Self {
            config: config.voice,
            motion: profiles(config, animations),
            state,
            bubble: None,
            closing: None,
            locked: false,
            _listener: ui::spawn(async move {
                while changes.recv().await.is_ok() {
                    // Waiting for the shell merges the changes that arrive meanwhile into one.
                    ui::ask(|shell, _| {
                        if let Some(voice) = &mut shell.voice {
                            voice.refresh(&shell.displays);
                        }
                    })
                    .await;
                }
            }),
        })
    }

    pub fn set_locked(&mut self, locked: bool, outputs: &HashMap<String, Output>) {
        self.locked = locked;
        if locked {
            self.close();
        } else {
            self.refresh(outputs);
        }
    }

    pub fn displays_changed(&mut self, outputs: &HashMap<String, Output>) {
        if let Some((id, _)) = &self.bubble
            && !outputs.values().any(|output| output.id == *id)
        {
            self.close();
        }
        self.refresh(outputs);
    }

    fn close(&mut self) {
        self.bubble = None;
        self.closing = None;
    }

    fn refresh(&mut self, outputs: &HashMap<String, Output>) {
        if self.locked {
            return;
        }
        let shown = self.state.lock().unwrap().shown();
        if let Some((_, bubble)) = &self.bubble {
            bubble.update(|bubble| bubble.show(shown));
            if shown {
                self.closing = None;
            } else if self.closing.is_none() {
                self.closing = Some(ui::after(self.motion.1.duration, |shell, _| {
                    if let Some(voice) = &mut shell.voice {
                        voice.close();
                    }
                }));
            }
        } else if shown {
            let focused = routing::target_names(
                &ui::model().read().hyprland,
                outputs,
                &MonitorTarget::Focused,
                None,
            );
            // Hyprland may still report the monitor that was just unplugged as focused.
            let output = focused
                .ok()
                .and_then(|names| outputs.get(&names[0]))
                .or_else(|| outputs.values().next());
            // Without an output, the next one to connect shows it.
            if let Some(output) = output {
                let bubble = Bubble::open(output, self.config, self.motion, self.state.clone());
                self.bubble = Some((output.id.clone(), bubble));
            }
        }
    }
}
