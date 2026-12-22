//! A separate Island controller for the overview. It shares panel actions and
//! snapshots, but never changes the desktop island's page, focus or geometry.
use super::*;
use crate::gpui_shell::circles::Expanded;

pub(super) struct Column {
    forecast: Option<content::Forecast>,
    unavailable: bool,
    circles: Expanded,
}
impl Column {
    pub(super) fn new(config: &AppConfig, model: &Entity<ShellState>, cx: &App) -> Self {
        Self {
            forecast: None,
            unavailable: false,
            circles: Expanded::new(config, model, cx),
        }
    }
}

pub(super) fn geometry(
    layout: &mut Layout,
    settings: crate::config::OverviewConfig,
) -> (Size<Pixels>, LayerShellOptions) {
    let gutter = f32::from(layout.output.width) * (1. - settings.fraction() as f32) / 2.;
    let width = f32::from(settings.widget_width.clamp(420, 640));
    layout.scale = layout
        .scale
        .min(gutter / (width + 40.))
        .min((f32::from(layout.output.height) / 1420.).max(0.65));
    let pad = layout.scaled(16.);
    let extent = size(layout.scaled(width), layout.output.height - pad * 2.);
    (
        extent,
        LayerShellOptions {
            namespace: "mithshell-overview-column".into(),
            layer: Layer::Overlay,
            anchor: Anchor::LEFT | Anchor::TOP,
            margin: Some((pad, px(0.), px(0.), pad)),
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        },
    )
}

impl Island {
    pub(super) fn attach_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.set_rem_size(self.layout.scaled(16.));
        self.subscriptions = vec![
            cx.observe_in(&self.model, window, |this, _, w, cx| {
                this.refresh_column(w, cx)
            }),
            cx.observe_in(&self.tray_ui, window, |_, _, _, cx| cx.notify()),
            cx.observe_window_visibility(window, |this, _, w, cx| this.sync_clock(w, cx)),
        ];
        self.refresh_column(window, cx);
    }

    pub(super) fn refresh_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(column) = &mut self.column else {
            return;
        };
        let state = self.model.read(cx);
        let mut dashboard = Content::read(
            state,
            &self.monitor,
            Some(Tab::Dashboard),
            &self.config,
            false,
            false,
            false,
        );
        if let Content::Dashboard(_, data) = &mut dashboard {
            data.inhibition = panel::inhibition(cx);
        }
        let colors = Colors::from(styles::palette(cx));
        let forecast = state.weather.as_ref().map(content::Forecast::from);
        let unavailable = forecast.is_none() && state.weather_failed;
        let circles_changed = column
            .circles
            .refresh(state, self.selected_service.as_deref(), cx);
        if self
            .tray_ui
            .read(cx)
            .island_menu_retired(window, &state.tray)
        {
            self.tray_ui.update(cx, TrayUi::dismiss);
        }
        if dashboard != self.content
            || colors != self.colors
            || circles_changed
            || forecast != column.forecast
            || unavailable != column.unavailable
        {
            self.content = dashboard;
            self.colors = colors;
            column.forecast = forecast;
            column.unavailable = unavailable;
            cx.notify();
        }
        self.sync_clock(window, cx);
        self.sync_history_tick(
            self.content.shows_history()
                || self
                    .config
                    .circles
                    .contains(crate::config::CircleModule::Notifications),
            cx,
        );
    }

    pub(super) fn render_column(
        &self,
        column: &Column,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let Content::Dashboard(header, data) = &self.content else {
            return div().id("loading-column");
        };
        let colors = self.colors;
        let frame = || {
            div()
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .gap_2()
                .rounded_xl()
                .overflow_hidden()
                .bg(colors.surface)
                .border_1()
                .border_color(colors.outline)
        };
        let pad = self.layout.scaled(14.);
        let width = self.size.width - px(2.);
        let stat = |label, value: String| {
            div()
                .flex()
                .flex_col()
                .child(panel::caption(label, colors))
                .child(value)
        };
        let header = panel::row()
            .flex_none()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.primary)
                            .child(self.clock.clone()),
                    )
                    .child(self.date.clone()),
            )
            .child(stat("UPTIME", panel::age(header.uptime)))
            .child(stat("LAST UPDATE", panel::update_age(header.last_update)))
            .children(header.battery.map(|b| stat("BATTERY", format!("{b}%"))));
        // Only the history list may shrink. The forecast and both expanded
        // circles reserve their natural heights before history gets the rest.
        let dashboard = frame()
            .flex_initial()
            .min_h(rems(26.))
            .p(pad)
            .child(header)
            .child(
                self.hardware(&data.hardware, width - pad * 2., cx)
                    .flex_none(),
            )
            .child(self.dashboard(data, cx).p_0().flex_initial().min_h_0());
        let weather = frame()
            .p(pad)
            .child(self.forecast(column.forecast.as_ref(), column.unavailable))
            .children(self.calendar(cx));
        let circles = column.circles.render(
            &self.tray_ui,
            &self.tray_scroll,
            width,
            self.layout.scale,
            colors,
            window,
            cx,
        );
        div()
            .id("overview-column")
            .size_full()
            .overflow_y_scroll()
            .text_color(colors.text)
            .font_family("monospace")
            .text_size(rems(0.8))
            .child(self.pointer_events(cx))
            .child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_3()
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
    fn fits_left_gutter_without_reserving_space_or_keyboard_focus() {
        for (width, height) in [
            (5120., 1440.),
            (3840., 2160.),
            (1920., 1080.),
            (2560., 1440.),
        ] {
            let mut layout =
                Layout::new(&AppConfig::default(), "test", size(px(width), px(height)));
            let (extent, options) = geometry(&mut layout, Default::default());
            let (top, _, _, left) = options.margin.unwrap();
            let gutter =
                width * (1. - crate::config::OverviewConfig::default().fraction() as f32) / 2.;
            assert!(left + extent.width + left <= px(gutter));
            assert_eq!(extent.height + top * 2., px(height));
            assert!(matches!(
                options.keyboard_interactivity,
                KeyboardInteractivity::None
            ));
            assert_eq!(options.exclusive_zone, Some(px(-1.)));
            assert!(matches!(options.layer, Layer::Overlay));
        }
    }
}
