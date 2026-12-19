use super::{content::Content, transition::Stage};
use crate::{
    config::AppConfig,
    rune_shell::{
        kit::{Rect, Size, rect, rounded_region, size},
        launcher, styles,
    },
};

pub(super) const PANEL_STYLE: &str = "box.island-surface box.island-panel-viewport";
pub(super) const PILL_STYLE: &str = "box.island-surface button.compact-pill";
pub(super) fn face_style(stage: Stage) -> &'static str {
    match stage {
        Stage::Peek | Stage::Dashboard | Stage::Weather => {
            "box.island-surface.island-persistent.island-expanded button.compact-pill.island-expanded-pill"
        }
        Stage::Media => "box.island-surface button.compact-pill.media-pill",
        Stage::Osd => "box.island-surface button.compact-pill.osd-content",
        Stage::Notification => "box.island-surface button.compact-pill.notification-pill",
        Stage::Search => "box.island-surface",
        Stage::Idle => PILL_STYLE,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub width: f32,
    pub height: f32,
    pub y: f32,
    pub header: f32,
    pub radius: f32,
    pub panel_top_radius: f32,
    pub panel_bottom_radius: f32,
}

/// Unscaled width at which "00.0 / 00.0 GiB" fits a half-width hardware card.
const HARDWARE_MIN_WIDTH: f32 = 400.;

impl Frame {
    pub fn extent(self) -> Size {
        size(self.width.round(), (self.y + self.height).ceil())
    }

    pub fn interpolate(self, to: Self, t: f32) -> Self {
        let mix = |from: f32, to: f32| from + (to - from) * t;
        Self {
            width: mix(self.width, to.width),
            height: mix(self.height, to.height),
            y: mix(self.y, to.y),
            header: mix(self.header, to.header),
            radius: mix(self.radius, to.radius),
            panel_top_radius: mix(self.panel_top_radius, to.panel_top_radius),
            panel_bottom_radius: mix(self.panel_bottom_radius, to.panel_bottom_radius),
        }
    }
}

pub(super) struct Layout {
    pub scale: f32,
    pub output: Size,
    pub top: f32,
    pub zone: f32,
    lift: f32,
    peek_factor: f32,
    pill_max: f32,
}

impl Layout {
    pub fn new(config: &AppConfig, monitor: &str, output: Size) -> Self {
        let scale = config.shell.scale_for(monitor, output.width.into());
        let peek = config.shell.motion.map(|m| m.peek);
        let factor = config.media.max_width_factor as f32;
        Self {
            scale,
            output,
            top: ((config.shell.top_margin as f32 * scale).round()),
            zone: ((config.shell.exclusive_zone as f32 * scale).round()),
            lift: ((peek.map_or(16., |p| p.lift as f32) * scale).round()),
            peek_factor: peek.map_or(1.1, |p| p.width_scale as f32),
            pill_max: 224.
                * if factor.is_nan() {
                    1.8
                } else {
                    factor.clamp(1., 2.)
                },
        }
    }

    pub fn scaled(&self, n: f32) -> f32 {
        (n * self.scale).round()
    }

    fn available_height(&self) -> f32 {
        (self.output.height - self.top.max(0.)).max(1.)
    }

    pub fn shadow_headroom(&self) -> f32 {
        self.top.max(0.)
    }

    pub fn layer_top(&self) -> f32 {
        self.top - self.shadow_headroom()
    }

    pub fn layer_zone(&self) -> f32 {
        if self.zone > 0. {
            self.zone + self.shadow_headroom()
        } else {
            self.zone
        }
    }

    fn panel_width(&self, reference: f32) -> f32 {
        (reference * (self.scale * 32. / 52.).max(1.))
            .max(self.scaled(240.))
            .min(self.scaled(780.))
    }

    pub fn backing_extent(&self) -> Size {
        let width = self
            .panel_width((500. * self.peek_factor).max(704.))
            .max(self.scaled(self.pill_max) + self.scaled(4.) * 2.)
            .max(self.scaled(launcher::WIDE_WIDTH));
        let (_, height, y) = self.search_geometry(true);
        size(
            width.min(self.output.width).round().max(1.),
            self.scaled(900.)
                .min(self.available_height())
                .max((height + y).ceil())
                + self.shadow_headroom(),
        )
    }

    fn search_geometry(&self, wide: bool) -> (f32, f32, f32) {
        let available = self.available_height();
        let height = self.scaled(620.).min(available);
        let y = (self.output.height * 0.2).min((available - height - self.scaled(56.)).max(0.));
        let width = if wide {
            launcher::WIDE_WIDTH
        } else {
            launcher::BASE_WIDTH
        };
        (self.scaled(width), height, y)
    }

    pub fn feedback_frame(&self, frame: Frame, content: &Content) -> Frame {
        if !matches!(content, Content::Osd(_) | Content::Notification(_)) {
            return frame;
        }
        let target = self.target(content, None);
        Frame {
            width: frame.width.min(target.width),
            height: frame.height.min(target.height),
            header: frame.header.min(target.height),
            radius: frame.radius.min(frame.height.min(target.height) / 2.),
            y: target.y,
            ..frame
        }
    }

    pub fn target(&self, content: &Content, natural_height: Option<f32>) -> Frame {
        let mut header = self.scaled(32.);
        let available = self.available_height();
        let (width, height, y) = match content {
            Content::Pill(h) => {
                let minimum = if h.playing { 224. } else { 128. };
                (
                    self.scaled(h.natural_width().clamp(minimum, self.pill_max)),
                    header,
                    0.,
                )
            }
            Content::Peek(..) | Content::Dashboard(..) | Content::Weather(..) => {
                let compact = header;
                let y = (self.lift - compact * 0.05).max(0.);
                header = compact
                    * (1. + 0.1 * (y / (self.scaled(16.) - compact * 0.05).max(1.)).clamp(0., 1.));
                let (reference, fallback) = match content {
                    Content::Peek(..) => (500. * self.peek_factor, 150.),
                    Content::Weather(..) => (704., 430.),
                    _ => (704., 400.),
                };
                let limit = self.scaled(900.).min(available) - self.lift - self.scaled(16.);
                // GTK floored the peek at its measured hardware content; the cards'
                // text scales with the output but the reference width does not.
                let floor = if matches!(content, Content::Peek(..)) {
                    self.scaled(HARDWARE_MIN_WIDTH)
                } else {
                    0.
                };
                let width = self.panel_width(reference).max(floor);
                let height = header / 2. + natural_height.unwrap_or(self.scaled(fallback));
                (width, height.min(limit.max(compact + 1.)), y)
            }
            Content::Search(_, wide) => self.search_geometry(*wide),
            Content::Osd(_) => (self.scaled(292.), self.scaled(36.), 0.),
            Content::Notification(_) => (self.scaled(280.), self.scaled(36.), 0.),
        };
        let y = y.min(available - 1.).round();
        let height = height.min(available - y).round().max(1.);
        let width = width.min(self.output.width).round().max(1.);
        let header = header.min(height);
        let radius = match content {
            Content::Search(..) => self.scaled(22.),
            Content::Osd(_) | Content::Notification(_) => height / 2.,
            _ => header / 2.,
        };
        Frame {
            width,
            height,
            header,
            radius: radius.min(width / 2.),
            panel_top_radius: 0.,
            panel_bottom_radius: if content.stage().panel() {
                self.scaled(30.)
            } else {
                0.
            },
            y,
        }
    }

    pub fn styled_target(&self, content: &Content, natural_height: Option<f32>) -> Frame {
        let mut frame = self.target(content, natural_height);
        let stage = content.stage();
        if let Some(radius) = styles::radius(face_style(stage)) {
            let height = if stage.persistent() {
                frame.header
            } else {
                frame.height
            };
            frame.radius = radius.min(frame.width.min(height) / 2.);
        }
        if stage.panel()
            && let Some(radius) = styles::radius(PANEL_STYLE)
        {
            let (_, panel) = self.parts(frame, frame.extent());
            let radius = radius.min(panel.width.min(panel.height) / 2.);
            frame.panel_top_radius = radius;
            frame.panel_bottom_radius = radius;
        }
        frame
    }

    pub fn parts(&self, frame: Frame, host: Size) -> (Rect, Rect) {
        let x = ((host.width - frame.width) / 2.).round();
        let inset = self.scaled(22.).min((frame.width - 1.).max(0.) / 2.);
        let h = frame.header.round();
        let y = frame.y.round() + self.shadow_headroom();
        let header = rect(x, y, frame.width.round(), h);
        let panel = rect(
            x + inset,
            y + h / 2.,
            (frame.width - inset * 2.).round(),
            (frame.height - h / 2.).round(),
        );
        (header, panel)
    }

    pub fn input(&self, frame: Frame, host: Size, persistent: bool, bridge: bool) -> Vec<Rect> {
        let (header, panel) = self.parts(frame, host);
        let mut region = Vec::new();
        if persistent {
            if frame.height > frame.header + 1. {
                rounded_region(
                    panel,
                    frame.panel_top_radius,
                    frame.panel_bottom_radius,
                    &mut region,
                );
            }
            rounded_region(header, frame.radius, frame.radius, &mut region);
        } else {
            let face = rect(header.x, header.y, frame.width, frame.height);
            rounded_region(face, frame.radius, frame.radius, &mut region);
        }
        let headroom = self.shadow_headroom();
        if bridge && header.y > headroom {
            // Moving the header beneath a stationary pointer must not cancel hover.
            region.push(rect(header.x, headroom, header.width, header.y - headroom));
        }
        region
    }
}
