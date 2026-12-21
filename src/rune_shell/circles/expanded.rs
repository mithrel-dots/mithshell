//! The configured modules, always expanded, for the overview's column.
use std::{cell::RefCell, rc::Rc};

use rune::El;

use super::{Content, SelectMedia, Settings, history, media, tray};
use crate::{
    circle::Mode,
    config::AppConfig,
    media::geometry::EXPANDED_HEIGHT,
    rune_shell::{
        ShellState,
        kit::{Colors, size},
        styles,
        tray_ui::TrayUi,
        ui::{self, Handle, Me},
    },
};

const PATH: &str = "box.island-surface.circle-surface.circle-expanded.overview-circle";

pub(in crate::rune_shell) struct Expanded {
    items: Vec<Content>,
    settings: Settings,
    history_height: f32,
    inhibition: history::Inhibition,
}

impl Expanded {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            items: [config.circles.left, config.circles.right]
                .into_iter()
                .filter_map(Content::new)
                .collect(),
            settings: Settings::new(config),
            history_height: config.overview.history_height(),
            inhibition: Default::default(),
        }
    }

    /// Returns whether a module looks different.
    pub fn refresh(&mut self, state: &ShellState, service: Option<&str>) -> bool {
        let inhibition = history::Inhibition::read();
        let mut changed = inhibition != self.inhibition;
        self.inhibition = inhibition;
        for item in &mut self.items {
            changed |= item.refresh(state, service);
        }
        changed
    }

    /// Each module's body, `width` wide, for a card on `surface`.
    pub fn views(
        &self,
        tray_ui: &Rc<RefCell<TrayUi>>,
        surface: &Handle,
        width: f32,
        scale: f32,
        colors: Colors,
    ) -> Vec<El> {
        let text_size = 12.8 * scale;
        let empty = |label: &'static str| {
            let text = styles::label(
                &format!("{PATH} label"),
                label,
                text_size,
                400.,
                colors.muted,
            );
            rune::row().w_full().h_full().center().child(text)
        };
        self.items
            .iter()
            .map(|item| {
                let (height, body) = match item {
                    Content::Tray(items) if items.is_empty() => (48., empty("No tray icons")),
                    Content::Tray(items) => (
                        48.,
                        tray::view(
                            items,
                            tray_ui,
                            surface,
                            &self.settings.tray,
                            Mode::HoverExpanded,
                            1.,
                            scale,
                            colors,
                            PATH,
                        ),
                    ),
                    Content::Notifications(rows) => (
                        self.history_height.min(180.) + 48.,
                        history::view(
                            rows,
                            self.settings.preview_count,
                            Mode::FullExpanded,
                            scale,
                            text_size,
                            colors,
                            &self.inhibition,
                            PATH,
                            Rc::new(|_, _| {}),
                        ),
                    ),
                    Content::Media(media) if media.borrow().empty() => {
                        (64., empty("No media playing"))
                    }
                    Content::Media(media) => {
                        let height = EXPANDED_HEIGHT as f32;
                        let frame = size(width, height * scale);
                        (height, self.media(media, surface, frame, scale, colors))
                    }
                };
                rune::el().w_full().h(height * scale).child(body)
            })
            .collect()
    }

    fn media(
        &self,
        media: &Rc<RefCell<media::Media>>,
        surface: &Handle,
        frame: crate::rune_shell::kit::Size,
        scale: f32,
        colors: Colors,
    ) -> El {
        let me = Me::new(media, surface);
        // The column has no clock of its own for the modules: ask for the next frame here.
        if media
            .borrow_mut()
            .poll(&me, scale, 1., &self.settings, true)
        {
            me.redraw();
        }
        let select: SelectMedia = Rc::new({
            let surface = surface.clone();
            move |service| {
                let surface = surface.clone();
                ui::defer(move |shell, _| {
                    let columns = shell.overview_columns.values();
                    for (_, column, _) in columns {
                        if ui::same_surface(column.handle(), &surface) {
                            column.update(|column| column.select_media_service(&service));
                        }
                    }
                });
            }
        });
        media
            .borrow()
            .view(&me, frame, scale, 1., colors, PATH, &select)
    }
}
