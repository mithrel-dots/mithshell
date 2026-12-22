use rune::{Cx, El, ScrollSpec, TextEdit};

use super::{
    geometry::{PANEL_STYLE, PILL_STYLE, face_style},
    *,
};
use crate::rune_shell::ui::{State, View};

const OSD: &str = "box.island-surface box.osd-content";

#[derive(Clone, Copy, PartialEq)]
pub(in crate::rune_shell) struct OsdFace {
    label: &'static str,
    icon: Icon,
    value: u8,
    colors: Colors,
    /// The extent and root font size of its own surface.
    standalone: Option<(Size, f32)>,
}

impl OsdFace {
    pub(super) fn new(state: &OsdState, colors: Colors) -> Self {
        let (label, icon) = match state.kind {
            OsdKind::Volume if state.muted => ("Muted", Icon::VolumeMuted),
            OsdKind::Volume if state.value == 0 => ("Volume", Icon::VolumeLow),
            OsdKind::Volume if state.value < 50 => ("Volume", Icon::VolumeMedium),
            OsdKind::Volume => ("Volume", Icon::VolumeHigh),
            OsdKind::Brightness => ("Brightness", Icon::Brightness),
            OsdKind::Workspace => ("Workspace", Icon::Workspace),
        };
        Self {
            label,
            icon,
            value: state.value,
            colors,
            standalone: None,
        }
    }

    pub fn standalone(self, extent: Size, rem: f32) -> Self {
        Self {
            standalone: Some((extent, rem)),
            ..self
        }
    }

    fn row(self, rem: f32) -> El {
        let row = rune::row()
            .w_full()
            .h_full()
            .items_center()
            .gap(rem * 0.625)
            .px(rem);
        styles::apply(OSD, row)
            .child(styles::chrome(self.icon, OSD, ".osd-icon", rem, self.colors.primary).el())
            .child(styles::text(
                &format!("{OSD} label.osd-title"),
                self.label,
                rem * 0.8,
            ))
            .child(rune::row().grow(1.).child(kit::meter(
                f32::from(self.value) / 100.,
                self.colors,
                &format!("{OSD} progressbar.osd-progress"),
                "progress",
                rem,
            )))
            .child(styles::label(
                &format!("{OSD} label.osd-value"),
                self.value.to_string(),
                rem * 0.8,
                700.,
                self.colors.primary,
            ))
    }
}

/// On its own surface above a fullscreen window.
impl View for OsdFace {
    fn view(&self, _: &Me<Self>, _: &TextEdit, _: &mut Cx<State>) -> El {
        let (extent, rem) = self.standalone.expect("the OSD has its own surface");
        let limit = extent.height.min(extent.width) / 2.;
        let radius = styles::radius(face_style(Stage::Osd))
            .unwrap_or(limit)
            .min(limit);
        let face = rune::el()
            .w_full()
            .h_full()
            .fill(self.colors.surface.into())
            .border(1., self.colors.outline.into())
            .border_layout();
        styles::apply("box.island-surface", face)
            .radius(radius)
            .clip_rounded(radius)
            .child(self.row(rem))
    }
}

impl Island {
    fn osd_row(&self, me: &Me<Self>, face: OsdFace) -> El {
        rune::el()
            .key("dismiss-osd")
            .w_full()
            .h_full()
            .role("button")
            .label(format!("{}: {}. Dismiss", face.label, face.value))
            .focus_ring(1., -1., self.colors.primary.into())
            .focus_ring_radius(self.sample.frame.radius)
            .cursor(rune::Cursor::Pointer)
            .on_press(me.on(|island, _| island.dismiss_osd()))
            .child(face.row(self.rem()))
    }

    /// The panel below the header, clipped by its own animated viewport.
    fn panel(
        &self,
        me: &Me<Self>,
        content: &Content,
        outgoing: bool,
        both_panels: bool,
        opacity: f32,
    ) -> El {
        let frame = self.layout.feedback_frame(self.sample.frame, content);
        let (_, panel) = self.layout.parts(frame, self.size);
        let stage = content.stage();
        let rem = self.rem();
        let border = 2.;
        // Rows stay clear of the panel's rounded corners.
        let radius = frame.panel_top_radius.max(frame.panel_bottom_radius);
        let gutter = self
            .layout
            .scaled(12.)
            .max((radius * (1. - std::f32::consts::FRAC_1_SQRT_2)).ceil());
        let edge_clip = |r: f32| {
            let run = (r - gutter).max(0.);
            (r - (r * r - run * run).sqrt()).ceil()
        };
        let top_clip = edge_clip(frame.panel_top_radius);
        let bottom_clip = edge_clip(frame.panel_bottom_radius);
        let width = (panel.width - gutter * 2. - border * 2.).max(1.);
        let tabs_progress = if both_panels {
            self.sample.tabs
        } else {
            f32::from(stage.tabs())
        };
        let tab_space = rem * 3.;
        let mut body = rune::col();
        if tabs_progress > 0.
            && let Some(header) = content.header()
        {
            let tab = if stage == Stage::Weather {
                Tab::Weather
            } else {
                Tab::Dashboard
            };
            body = body.child(
                rune::el()
                    .key("tabs")
                    .h(tab_space * tabs_progress)
                    .w(width)
                    .clip_rounded(0.)
                    .opacity(tabs_progress)
                    .child(self.tabs(me, tab, header).h(rem * 2.5)),
            );
        }
        let hardware = match content {
            Content::Peek(_, data) => Some(data),
            Content::Dashboard(_, details) => Some(&details.hardware),
            _ => None,
        };
        if let Some(data) = hardware {
            body = body.child(self.hardware(data, width).key("shared-hardware"));
        }
        match content {
            Content::Dashboard(_, details) => {
                body = body.child(
                    self.dashboard(me, details)
                        .key("dashboard")
                        .mt(rem * 0.5)
                        .opacity(self.sample.dashboard),
                );
            }
            Content::Peek(..) if both_panels => {
                if let Some(Content::Dashboard(_, details)) = self.outgoing.as_ref() {
                    body = body.child(
                        rune::el().h(0.).child(
                            self.dashboard(me, details)
                                .key("dashboard")
                                .absolute(0., rem * 0.5)
                                .w(width)
                                .opacity(self.sample.dashboard)
                                .inert(),
                        ),
                    );
                }
            }
            Content::Weather(_, forecast, unavailable) => {
                body = body.child(
                    rune::col()
                        .key("weather")
                        .gap(rem * 0.5)
                        .opacity(opacity)
                        .child(self.forecast(forecast.as_ref(), *unavailable))
                        .children(self.calendar(me)),
                );
            }
            _ => {}
        }
        let correction = tab_space * (f32::from(stage.tabs()) - tabs_progress);
        // The viewport clips height; all rows use its live inner width.
        let mut natural = rune::col()
            .key("natural")
            .w(width)
            .pt((self.layout.scaled(28.) - top_clip).max(0.))
            .child(body);
        let rows = (stage, correction, top_clip + gutter);
        self.rows.set((!outgoing).then_some(rows));
        // In motion, `poll` reads the height: Rune answers every report with a rebuild no one sees.
        if !outgoing && self.animation.is_none() {
            natural =
                natural.on_layout_tx(me.on_with(move |island, [_, _, _, height]: [f32; 4], tx| {
                    if !island.measured(rows, height) {
                        tx.live_only();
                    }
                }));
        }
        let viewport = panel
            .place(rune::el())
            .key("viewport")
            .border(border, self.colors.primary.alpha(0.35).into())
            .border_layout()
            .fill(self.colors.surface.into());
        let viewport = styles::apply(PANEL_STYLE, viewport);
        // The header covers the top edge.
        let (side, color) = (viewport.vis.border_width(), viewport.vis.border());
        let viewport = viewport
            .border_sides([0., side, side, side], color)
            .corners([
                frame.panel_top_radius,
                frame.panel_top_radius,
                frame.panel_bottom_radius,
                frame.panel_bottom_radius,
            ])
            .px(gutter)
            .pt(top_clip)
            .pb(bottom_clip)
            .child(
                rune::col()
                    .key("panel-scroll")
                    .w_full()
                    .h_full()
                    .scroll(ScrollSpec::default())
                    .child(natural),
            );
        if both_panels || stage == Stage::Dashboard && self.persistent_header() {
            viewport
        } else {
            viewport.opacity(opacity)
        }
    }

    pub(super) fn pill_border_default(&self) -> styles::Rgba {
        if self.sample.date > 0. {
            self.colors.primary.alpha(0.42)
        } else {
            self.colors.outline
        }
    }

    pub(super) fn page(
        &self,
        me: &Me<Self>,
        content: &Content,
        outgoing: bool,
        edit: &TextEdit,
        cx: &mut Cx<State>,
    ) -> El {
        let frame = self.layout.feedback_frame(self.sample.frame, content);
        let stage = content.stage();
        let (header, _) = self.layout.parts(frame, self.size);
        let opacity = if outgoing {
            self.sample.outgoing
        } else {
            self.sample.incoming
        };
        let mut root = rune::el()
            .key(if outgoing { "outgoing" } else { "current" })
            .absolute(0., 0.)
            .size(self.size.width, self.size.height);
        if outgoing || opacity == 0. && !stage.persistent() {
            root = root.inert();
        }
        // Panel-to-panel transitions keep one viewport and one set of shared rows.
        let both_panels = self.content.stage().panel()
            && self
                .outgoing
                .as_ref()
                .is_some_and(|page| page.stage().panel());
        if stage.panel() && !(both_panels && outgoing) {
            root = root.child(self.panel(me, content, outgoing, both_panels, opacity));
        }
        let Some(data) = content.header() else {
            let bounds = rect(header.x, header.y, frame.width, frame.height);
            let block = bounds
                .place(rune::el())
                .key("block")
                .radius(frame.radius)
                .clip_rounded(frame.radius)
                .opacity(opacity);
            // The launcher's card has this look itself. Twice, it would hide what is behind it.
            let block = if stage == Stage::Search {
                block
            } else {
                let block = block
                    .border(1., self.colors.outline.into())
                    .border_layout()
                    .fill(self.colors.surface.into());
                let block = styles::apply("box.island-surface", block).radius(frame.radius);
                let shade = bounds.place(rune::el()).key("shade").opacity(opacity);
                root = root.child(styles::cast_shadow(PILL_STYLE, shade, frame.radius));
                styles::shadows(PILL_STYLE, block)
            };
            return root.child(match content {
                Content::Search(view, _) => {
                    let search = Me::new(view, me.surface());
                    block.child(view.borrow().view(&search, edit, cx))
                }
                Content::Notification(pill) => block.child(pill.element(self.rem())),
                Content::Osd(face) => block.child(self.osd_row(me, *face)),
                _ => unreachable!(),
            });
        };
        let persistent = self.persistent_header() && stage.persistent();
        if outgoing && persistent {
            return root;
        }
        let pill = face_style(stage);
        let contents = self.header(me, data, self.tab.is_some());
        let contents = if stage == Stage::Media {
            let target = self.layout.target(content, None);
            rune::row()
                .w_full()
                .h_full()
                .justify_center()
                .child(contents.w(header.width.min(target.width)))
        } else {
            contents
        };
        let face = header
            .place(rune::el())
            .key("pill")
            .border(2., self.pill_border_default().into())
            .border_layout()
            .fill(self.colors.surface.into());
        let face = styles::hover(pill, styles::apply("box.island-surface", face));
        let mut face = self
            .pill_border
            .color()
            .filter(|_| !outgoing && stage.persistent())
            .into_iter()
            .fold(face, |face, color| {
                let width = face.vis.border_width();
                face.border(width, color.into())
            })
            .radius(frame.radius)
            .clip_rounded(frame.radius);
        let mut shade = header.place(rune::el()).key("shade");
        if !persistent {
            face = face.opacity(opacity);
            shade = shade.opacity(opacity);
        }
        // Closing retains a dashboard-sized buffer behind the pill.
        let closing_panel = matches!(stage, Stage::Idle | Stage::Media)
            && self
                .outgoing
                .as_ref()
                .is_some_and(|page| page.stage().panel());
        if !closing_panel {
            root = root.child(styles::cast_shadow(pill, shade, frame.radius));
        }
        if let Some(percent) = data.battery.filter(|p| *p > 0 && self.config.battery.wave) {
            face = face.child(visuals::battery(
                percent,
                self.config.battery,
                self.colors.primary,
                self.decorative_motion().then_some(self.wave_epoch),
                &self.wave_frame,
            ));
        }
        root.child(face.child(contents))
    }
}
