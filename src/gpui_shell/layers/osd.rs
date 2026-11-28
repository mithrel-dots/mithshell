use std::time::Instant;

use gpui::{
    App, AppContext, DisplayId, Pixels, Render, Size,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    px,
};

use super::{OwnedWindow, options};
use crate::{config::AppConfig, gpui_shell::notices, state::Urgency};

/// Fullscreen feedback has its own tight, click-through surface. The island,
/// its reservation, any open dashboard and keyboard focus all stay in place.
pub(in crate::gpui_shell) struct FullscreenOsd<V: Render> {
    display: DisplayId,
    allowed: bool,
    deadline: Option<Instant>,
    window: Option<OwnedWindow<V>>,
}

impl<V: Render + PartialEq> FullscreenOsd<V> {
    pub(in crate::gpui_shell) fn new(display: DisplayId, config: &AppConfig) -> Self {
        Self {
            display,
            allowed: config.osd.follow_notifications
                && config.notifications.overlay_applies(Urgency::Normal, true),
            deadline: None,
            window: None,
        }
    }

    /// Select a surface on a *new* OSD request. A subsequent fullscreen or
    /// monitor-focus event must not move an already visible OSD.
    pub(in crate::gpui_shell) fn select(
        &mut self,
        fullscreen: bool,
        launcher_open: bool,
        deadline: Instant,
    ) {
        self.deadline = (self.allowed && fullscreen && !launcher_open).then_some(deadline);
    }

    pub(in crate::gpui_shell) fn visible(&self, cx: &App) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.handle.read(cx).is_ok())
    }

    /// Returns whether to omit this request from the main island. A pill
    /// (embedded or fullscreen) temporarily hides the surface, not the request.
    /// The island owns its single replaceable expiry timer.
    pub(in crate::gpui_shell) fn sync(
        &mut self,
        connector: &str,
        face: Option<V>,
        extent: Size<Pixels>,
        top: Pixels,
        rem_size: Pixels,
        cx: &mut App,
    ) -> bool {
        let Some(face) = face else {
            self.window = None;
            self.deadline = None;
            return false;
        };
        let Some(deadline) = self.deadline else {
            self.window = None;
            return false;
        };
        // The pill may clear before the event loop delivers an overdue timer.
        if Instant::now() >= deadline || notices::pill(connector, cx).is_some() {
            self.window = None;
            return true;
        }
        if let Some(window) = &self.window {
            if let Err(error) = window.handle.update(cx, |old, window, cx| {
                if window.viewport_size() != extent {
                    window.resize(extent);
                }
                window.set_rem_size(rem_size);
                if *old != face {
                    *old = face;
                    cx.notify();
                }
            }) {
                self.window = None;
                self.deadline = None;
                log::warn!("cannot update fullscreen OSD: {error:#}");
            }
            return self.deadline.is_some();
        }
        let layer = LayerShellOptions {
            namespace: "mithshell-osd-overlay".into(),
            layer: Layer::Overlay,
            anchor: Anchor::TOP,
            margin: Some((top, px(0.), px(0.), px(0.))),
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        };
        let result = options(self.display, extent, layer, cx).and_then(|options| {
            cx.open_window(options, |window, cx| {
                window.set_rem_size(rem_size);
                window.set_input_region(Some(&[]));
                cx.new(|_| face)
            })
        });
        match result {
            Ok(handle) => {
                self.window = Some(OwnedWindow {
                    handle,
                    app: cx.to_async(),
                })
            }
            Err(error) => {
                self.deadline = None;
                log::warn!("cannot open fullscreen OSD: {error:#}");
            }
        }
        self.deadline.is_some()
    }
}
