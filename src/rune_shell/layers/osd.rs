use std::time::Instant;

use rune::{Align, OverlayInput, OverlayPlacement, ScreenEdge, WaylandLayer};

use crate::{
    config::AppConfig,
    rune_shell::{island::OsdFace, kit::Size, layers, notices, outputs::Output, ui::Surface},
    state::Urgency,
};

/// Fullscreen feedback has its own tight, click-through surface. The island,
/// its reservation, any open dashboard and keyboard focus all stay in place.
pub(in crate::rune_shell) struct FullscreenOsd {
    output: Output,
    allowed: bool,
    deadline: Option<Instant>,
    surface: Option<(Surface<OsdFace>, Size)>,
}

impl FullscreenOsd {
    pub fn new(output: Output, config: &AppConfig) -> Self {
        Self {
            output,
            allowed: config.osd.follow_notifications
                && config.notifications.overlay_applies(Urgency::Normal, true),
            deadline: None,
            surface: None,
        }
    }

    /// Select a surface on a *new* OSD request. A subsequent fullscreen or
    /// monitor-focus event must not move an already visible OSD.
    pub fn select(&mut self, fullscreen: bool, launcher_open: bool, deadline: Instant) {
        self.deadline = (self.allowed && fullscreen && !launcher_open).then_some(deadline);
    }

    pub fn visible(&self) -> bool {
        self.surface.is_some()
    }

    /// Returns whether to omit this request from the main island. A pill
    /// (embedded or fullscreen) temporarily hides the surface, not the request.
    /// The island owns its single replaceable expiry timer.
    pub fn sync(
        &mut self,
        connector: &str,
        face: Option<OsdFace>,
        extent: Size,
        top: f32,
        rem: f32,
    ) -> bool {
        let Some(face) = face else {
            self.surface = None;
            self.deadline = None;
            return false;
        };
        let Some(deadline) = self.deadline else {
            self.surface = None;
            return false;
        };
        // The pill may clear before the event loop delivers an overdue timer.
        if Instant::now() >= deadline || notices::pill(connector).is_some() {
            self.surface = None;
            return true;
        }
        let face = face.standalone(extent, rem);
        if let Some((surface, size)) = &mut self.surface {
            if *size != extent {
                *size = extent;
                surface.handle().resize(extent.into());
            }
            if *surface.read() != face {
                surface.update(|old| *old = face);
            }
            return true;
        }
        let placement = OverlayPlacement::Edge {
            edge: ScreenEdge::Top,
            margin: top,
            align: Align::Center,
            inset: 0.,
        };
        let mut spec = layers::spec(
            "mithshell-osd-overlay",
            &self.output.id,
            placement,
            extent.into(),
        )
        .wayland_layer(WaylandLayer::Overlay);
        spec.options.input = OverlayInput::None;
        self.surface = Some((Surface::open(spec, face), extent));
        true
    }
}
