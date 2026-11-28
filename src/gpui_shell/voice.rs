//! One passive Ginkgo layer surface, created only when the shared model has
//! something to show. Ginkgo, not either shell, owns capture and note storage.
#[path = "voice/bubble.rs"]
mod bubble;

use gpui::{App, AppContext, Context, Entity, Rgba, Subscription, Task, WindowHandle, rgb};

use super::{SharedState, profiles, socket_path, subscribe};
use crate::{
    config::{AppConfig, VoiceConfig},
    motion::Profile,
    state::Palette,
};
use bubble::{Bubble, Caption};

/// Hold this entity for the daemon lifetime. Like GTK, voice reads its settings
/// once at startup; a palette change can recolor the bubble without reconnecting.
pub struct Voice {
    config: VoiceConfig,
    motion: (Profile, Profile),
    colors: Colors,
    state: SharedState,
    window: Option<WindowHandle<Bubble>>,
    locked: bool,
    _listener: Task<()>,
    _subscriptions: [Subscription; 2],
}

impl Voice {
    pub fn start<M: 'static>(
        cx: &mut App,
        config: &AppConfig,
        no_global_services: bool,
        animations: bool,
        model: &Entity<M>,
        palette: fn(&M) -> &Palette,
    ) -> Option<Entity<Self>> {
        if no_global_services || !config.voice.enabled {
            return None;
        }
        let (state, changes) = subscribe(socket_path());
        Some(cx.new(|cx: &mut Context<Self>| {
            let theme = cx.observe(model, move |p, model, cx| {
                let colors = Colors::from(palette(model.read(cx)));
                if colors != p.colors {
                    p.colors = colors;
                    p.refresh(cx);
                }
            });
            let weak = cx.weak_entity();
            let displays = cx.observe_displays(move |_, cx| {
                let _ = weak.update(cx, |p, cx| {
                    if p.window.is_some_and(|handle| {
                        handle
                            .update(cx, |_, w, cx| w.display(cx).is_none())
                            .unwrap_or(true)
                    }) {
                        p.close(cx);
                    }
                    p.refresh(cx);
                });
            });
            cx.on_release(|p, cx| p.close(cx)).detach();
            let listener = cx.spawn(async move |this, cx| {
                while changes.recv().await.is_ok() {
                    if this.update(cx, |p, cx| p.refresh(cx)).is_err() {
                        break;
                    }
                }
            });
            Self {
                config: config.voice,
                motion: profiles(config, animations),
                colors: Colors::from(palette(model.read(cx))),
                state,
                _listener: listener,
                window: None,
                locked: false,
                _subscriptions: [theme, displays],
            }
        }))
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Colors {
    surface: Rgba,
    text: Rgba,
    muted: Rgba,
    outline: Rgba,
    primary: Rgba,
    tertiary: Rgba,
    error: Rgba,
}

impl From<&Palette> for Colors {
    fn from(p: &Palette) -> Self {
        let color = |s: &str, fallback| Rgba::try_from(s).unwrap_or_else(|_| rgb(fallback));
        Self {
            surface: color(&p.surface, 0x141318),
            text: color(&p.on_surface, 0xe6e0e9),
            muted: color(&p.on_surface_variant, 0xcac4d0),
            outline: color(&p.outline_variant, 0x49454f),
            primary: color(&p.primary, 0xd0bcff),
            tertiary: color(&p.tertiary, 0xe2bada),
            error: color(&p.error, 0xffb4ab),
        }
    }
}

impl Voice {
    pub(crate) fn set_locked(&mut self, locked: bool, cx: &mut App) {
        self.locked = locked;
        if locked {
            self.close(cx);
        } else {
            self.refresh(cx);
        }
    }

    fn refresh(&mut self, cx: &mut App) {
        if self.locked {
            return;
        }
        let (shown, caption) = {
            let state = self.state.lock().unwrap();
            let shown = state.shown();
            if !shown && self.window.is_none() {
                return;
            }
            (shown, Caption::from(&*state))
        };
        if let Some(handle) = self.window {
            if handle
                .update(cx, |view, window, cx| {
                    view.update(shown, &caption, self.colors, window, cx);
                })
                .is_ok()
            {
                return;
            }
            self.window = None;
        }
        if shown && !cx.displays().is_empty() {
            match Bubble::open(
                cx,
                self.config,
                self.motion,
                self.colors,
                self.state.clone(),
                caption,
            ) {
                Ok(handle) => self.window = Some(handle),
                Err(error) => log::warn!("cannot show Ginkgo voice bubble: {error:#}"),
            }
        }
    }

    fn close(&mut self, cx: &mut App) {
        if let Some(handle) = self.window.take() {
            let _ = handle.update(cx, |_, w, _| w.remove_window());
        }
    }
}
