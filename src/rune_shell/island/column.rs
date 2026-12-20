//! A separate Island controller for the overview. It shares panel actions and
//! snapshots, but never changes the desktop island's page, focus or geometry.
use rune::El;

use super::*;

pub(super) struct Column {
    _forecast: Option<content::Forecast>,
}

impl Column {
    pub(super) fn new(_config: &AppConfig) -> Self {
        Self { _forecast: None }
    }
}

/// Its top left on the output.
pub(super) fn origin(layout: &Layout) -> (f32, f32) {
    (layout.scaled(16.), layout.scaled(16.))
}

pub(super) fn geometry(
    layout: &mut Layout,
    settings: crate::config::OverviewConfig,
) -> (Size, OverlayPlacement) {
    let gutter = layout.output.width * (1. - settings.fraction() as f32) / 2.;
    let width = f32::from(settings.widget_width.clamp(420, 640));
    layout.scale = layout
        .scale
        .min(gutter / (width + 40.))
        .min((layout.output.height / 1420.).max(0.65));
    let (x, y) = origin(layout);
    let extent = size(layout.scaled(width), layout.output.height - y * 2.);
    (
        extent,
        OverlayPlacement::Rect {
            x,
            y,
            width: extent.width,
            height: extent.height,
        },
    )
}

impl Island {
    pub(super) fn refresh_column(&mut self) -> bool {
        false
    }

    pub(super) fn column_view(&self, _me: &Me<Self>, _column: &Column) -> El {
        rune::el()
    }
}
