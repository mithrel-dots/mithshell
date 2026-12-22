//! A separate Island controller for the overview. It shares panel actions and
//! snapshots, but never changes the desktop island's page, focus or geometry.
use rune::{El, ScrollSpec, Spring};

use super::{
    panel::{caption, row, text},
    *,
};
use crate::{config::CircleModule, rune_shell::circles::Expanded};

pub(super) struct Column {
    forecast: Option<content::Forecast>,
    unavailable: bool,
    circles: Expanded,
}

impl Column {
    pub(super) fn new(config: &AppConfig) -> Self {
        Self {
            forecast: None,
            unavailable: false,
            circles: Expanded::new(config),
        }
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
    /// Returns whether the column looks different.
    pub(super) fn refresh_column(&mut self) -> bool {
        let Some(column) = &mut self.column else {
            return false;
        };
        let model = ui::model();
        let state = model.read();
        let mut dashboard = Content::read(
            &state,
            &self.monitor,
            Some(Tab::Dashboard),
            &self.config,
            false,
            false,
            false,
        );
        if let Content::Dashboard(_, data) = &mut dashboard {
            data.inhibition = panel::inhibition();
        }
        let colors = Colors::from(&*styles::palette());
        let forecast = state.weather.as_ref().map(content::Forecast::from);
        let unavailable = forecast.is_none() && state.weather_failed;
        let circles_changed = column
            .circles
            .refresh(&state, self.selected_service.as_deref());
        let surface = self.me.as_ref().map(Me::surface);
        let mut tray = self.tray_ui.borrow_mut();
        if surface.is_some_and(|surface| tray.island_menu_retired(surface, &state.tray)) {
            tray.dismiss();
        }
        drop(tray);
        drop(state);
        let changed = circles_changed
            || dashboard != self.content
            || colors != self.colors
            || forecast != column.forecast
            || unavailable != column.unavailable;
        column.forecast = forecast;
        column.unavailable = unavailable;
        self.content = dashboard;
        self.colors = colors;
        self.sync_clock();
        self.sync_history_tick(
            self.content.shows_history()
                || self.config.circles.contains(CircleModule::Notifications),
        );
        changed
    }

    pub(super) fn column_view(&self, me: &Me<Self>, column: &Column) -> El {
        let Content::Dashboard(header, data) = &self.content else {
            return rune::el();
        };
        let (colors, rem) = (self.colors, self.rem());
        let frame = || {
            rune::col()
                .gap(rem * 0.5)
                .radius(rem * 0.75)
                .clip_rounded(rem * 0.75)
                .fill(colors.surface.into())
                .border(1., colors.outline.into())
                .border_layout()
        };
        let pad = self.layout.scaled(14.);
        let width = self.size.width - 2.;
        let stat = |name, value: String| {
            rune::col()
                .child(caption(name, colors, rem))
                .child(text(value, colors, rem))
        };
        let header = row(rem)
            .justify_between()
            .child(
                rune::col()
                    .child(panel::title(self.clock.as_str(), colors, rem))
                    .child(text(self.date.as_str(), colors, rem)),
            )
            .child(stat("UPTIME", panel::age(header.uptime)))
            .child(stat("LAST UPDATE", panel::update_age(header.last_update)))
            .children(header.battery.map(|b| stat("BATTERY", format!("{b}%"))));
        // Only the history list may shrink. The forecast and both expanded
        // circles reserve their natural heights before history gets the rest.
        let dashboard = frame()
            .key("column-dashboard")
            .shrink()
            .min_h(rem * 26.)
            .padding(pad)
            .child(header)
            .child(self.hardware(&data.hardware, width - pad * 2.))
            .child(self.dashboard(me, data).padding(0.).shrink().min_h(0.));
        let weather = frame()
            .key("column-weather")
            .padding(pad)
            .child(self.forecast(column.forecast.as_ref(), column.unavailable))
            .children(self.calendar(me));
        let circles = column.circles.views(
            &self.tray_ui,
            me.surface(),
            width,
            self.layout.scale,
            colors,
        );
        rune::col()
            .key("overview-column")
            .motion(Spring::NONE)
            .w_full()
            .h_full()
            .scroll(ScrollSpec::default())
            .hit()
            .child(
                rune::col()
                    .h_full()
                    .gap(rem * 0.75)
                    .child(dashboard)
                    .child(weather)
                    .children(circles.into_iter().map(|body| frame().child(body))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_left_gutter() {
        for (width, height) in [
            (5120., 1440.),
            (3840., 2160.),
            (1920., 1080.),
            (2560., 1440.),
        ] {
            let mut layout = Layout::new(&AppConfig::default(), "test", size(width, height));
            let (extent, placement) = geometry(&mut layout, Default::default());
            let OverlayPlacement::Rect {
                x: left, y: top, ..
            } = placement
            else {
                panic!("the column has fixed bounds");
            };
            let fraction = crate::config::OverviewConfig::default().fraction() as f32;
            assert!(left + extent.width + left <= width * (1. - fraction) / 2.);
            assert_eq!(extent.height + top * 2., height);
        }
    }
}
