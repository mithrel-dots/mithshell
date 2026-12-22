//! Windowless, permanently expanded presentations for the overview.
use super::{Content, Settings, history, media, tray};
use crate::config::{AppConfig, CircleModule};
use crate::{
    circle::Mode,
    gpui_shell::{ShellState, island::Colors, tray_ui::TrayUi},
};
use gpui::{App, Entity, Pixels, Window, div, prelude::*, px, size};

pub(in crate::gpui_shell) struct Expanded {
    items: Vec<Content>,
    settings: Settings,
    history_height: f32,
    inhibition: history::Inhibition,
}

impl Expanded {
    pub(in crate::gpui_shell) fn new(
        config: &AppConfig,
        model: &Entity<ShellState>,
        cx: &App,
    ) -> Self {
        Self {
            items: [config.circles.left, config.circles.right]
                .into_iter()
                .filter(|m| *m != CircleModule::None)
                .map(|m| Content::new(m, model, None, cx))
                .collect(),
            settings: Settings::new(config),
            history_height: config.overview.history_height(),
            inhibition: history::Inhibition::read(cx),
        }
    }

    pub(in crate::gpui_shell) fn refresh(
        &mut self,
        state: &ShellState,
        selected: Option<&str>,
        cx: &App,
    ) -> bool {
        let inhibition = history::Inhibition::read(cx);
        let mut changed = inhibition != self.inhibition;
        self.inhibition = inhibition;
        for item in &mut self.items {
            changed |= item.refresh(state, selected);
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::gpui_shell) fn render(
        &self,
        ui: &Entity<TrayUi>,
        scroll: &gpui::ScrollHandle,
        width: Pixels,
        scale: f32,
        colors: Colors,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<gpui::Div> {
        let surface = "box.island-surface.circle-surface.circle-expanded";
        let empty = |label| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(colors.muted)
                .child(label)
                .into_any_element()
        };
        self.items
            .iter()
            .map(|item| {
                let (height, body) = match item {
                    Content::Tray(items) if items.is_empty() => (48., empty("No tray icons")),
                    Content::Tray(items) => (
                        48.,
                        tray::render(
                            items,
                            ui,
                            &self.settings.tray,
                            Mode::HoverExpanded,
                            1.,
                            scale,
                            colors,
                            scroll,
                            surface,
                            cx,
                        )
                        .into_any_element(),
                    ),
                    Content::Notifications(rows) => (
                        self.history_height.min(180.) + 48.,
                        history::render(
                            rows,
                            self.settings.preview_count,
                            Mode::FullExpanded,
                            scale,
                            colors,
                            &self.inhibition,
                            surface,
                            |_, _, _| {},
                            cx,
                        )
                        .into_any_element(),
                    ),
                    Content::Media(m) if m.empty() => (64., empty("No media playing")),
                    Content::Media(m) => {
                        let height = crate::media::geometry::EXPANDED_HEIGHT as f32;
                        (
                            height,
                            media::render(
                                m,
                                size(width, px(height * scale)),
                                scale,
                                1.,
                                surface,
                                &self.settings,
                                window,
                                cx,
                            ),
                        )
                    }
                };
                div().w_full().h(px(height * scale)).flex_none().child(body)
            })
            .collect()
    }
}
