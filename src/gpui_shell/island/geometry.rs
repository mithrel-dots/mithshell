use gpui::{App, Bounds, Pixels, Size, Styled, div, point, px, size};

use super::{content::Content, transition::Stage};
use crate::config::AppConfig;
use crate::gpui_shell::{launcher, styles};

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

pub(super) fn styled_radius(cx: &App, path: &str, rem: Pixels) -> Option<Pixels> {
    styles::apply(cx, path, div())
        .style()
        .corner_radii
        .top_left
        .map(|value| value.to_pixels(rem).max(px(0.)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub width: Pixels,
    pub height: Pixels,
    pub y: Pixels,
    pub header: Pixels,
    pub radius: Pixels,
    pub panel_top_radius: Pixels,
    pub panel_bottom_radius: Pixels,
}

/// Unscaled width at which "00.0 / 00.0 GiB" fits a half-width hardware card.
const HARDWARE_MIN_WIDTH: f32 = 400.;

impl Frame {
    pub fn extent(self) -> Size<Pixels> {
        size(self.width.round(), (self.y + self.height).ceil())
    }

    pub fn interpolate(self, to: Self, t: f32) -> Self {
        let mix = |from: Pixels, to: Pixels| from + (to - from) * t;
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
    pub output: Size<Pixels>,
    pub top: Pixels,
    pub zone: Pixels,
    lift: Pixels,
    peek_factor: f32,
    pill_max: f32,
}

impl Layout {
    pub fn new(config: &AppConfig, output: Size<Pixels>) -> Self {
        let explicit = config.shell.scale as f32;
        let scale = if explicit.is_finite() && explicit > 0. {
            explicit
        } else {
            (f32::from(output.width) / 2560.).clamp(1., 1.45)
        };
        let peek = config.shell.motion.map(|m| m.peek);
        let factor = config.media.max_width_factor as f32;
        Self {
            scale,
            output,
            top: px((config.shell.top_margin as f32 * scale).round()),
            zone: px((config.shell.exclusive_zone as f32 * scale).round()),
            lift: px((peek.map_or(16., |p| p.lift as f32) * scale).round()),
            peek_factor: peek.map_or(1.1, |p| p.width_scale as f32),
            pill_max: 224.
                * if factor.is_nan() {
                    1.8
                } else {
                    factor.clamp(1., 2.)
                },
        }
    }

    pub fn scaled(&self, n: f32) -> Pixels {
        px((n * self.scale).round())
    }

    fn available_height(&self) -> Pixels {
        (self.output.height - self.top.max(px(0.))).max(px(1.))
    }

    pub fn shadow_headroom(&self) -> Pixels {
        self.top.max(px(0.))
    }

    pub fn layer_top(&self) -> Pixels {
        self.top - self.shadow_headroom()
    }

    pub fn layer_zone(&self) -> Pixels {
        if self.zone > px(0.) {
            self.zone + self.shadow_headroom()
        } else {
            self.zone
        }
    }

    fn panel_width(&self, reference: f32) -> Pixels {
        px(reference * (self.scale * 32. / 52.).max(1.))
            .max(self.scaled(240.))
            .min(self.scaled(780.))
    }

    pub fn backing_extent(&self) -> Size<Pixels> {
        let width = self
            .panel_width((500. * self.peek_factor).max(704.))
            .max(self.scaled(self.pill_max) + self.scaled(4.) * 2.)
            .max(self.scaled(launcher::WIDE_WIDTH));
        let (_, height, y) = self.search_geometry(true);
        size(
            width.min(self.output.width).round().max(px(1.)),
            self.scaled(900.)
                .min(self.available_height())
                .max((height + y).ceil())
                + self.shadow_headroom(),
        )
    }

    fn search_geometry(&self, wide: bool) -> (Pixels, Pixels, Pixels) {
        let available = self.available_height();
        let height = self.scaled(620.).min(available);
        let y = (self.output.height * 0.2).min((available - height - self.scaled(56.)).max(px(0.)));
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

    pub fn target(&self, content: &Content, natural_height: Option<Pixels>) -> Frame {
        let mut header = self.scaled(32.);
        let available = self.available_height();
        let (width, height, y) = match content {
            Content::Pill(h) => {
                let minimum = if h.playing { 224. } else { 128. };
                (
                    self.scaled(h.natural_width().clamp(minimum, self.pill_max)),
                    header,
                    px(0.),
                )
            }
            Content::Peek(..) | Content::Dashboard(..) | Content::Weather(..) => {
                let compact = header;
                let y = (self.lift - compact * 0.05).max(px(0.));
                header = compact
                    * (1.
                        + 0.1
                            * (y / (self.scaled(16.) - compact * 0.05).max(px(1.))).clamp(0., 1.));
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
                    px(0.)
                };
                let width = self.panel_width(reference).max(floor);
                let height = header / 2. + natural_height.unwrap_or(self.scaled(fallback));
                (width, height.min(limit.max(compact + px(1.))), y)
            }
            Content::Search(_, wide) => self.search_geometry(*wide),
            Content::Osd(_) => (self.scaled(292.), self.scaled(36.), px(0.)),
            Content::Notification(_) => (self.scaled(280.), self.scaled(36.), px(0.)),
        };
        let y = y.min(available - px(1.)).round();
        let height = height.min(available - y).round().max(px(1.));
        let width = width.min(self.output.width).round().max(px(1.));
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
            panel_top_radius: px(0.),
            panel_bottom_radius: if content.stage().panel() {
                self.scaled(30.)
            } else {
                px(0.)
            },
            y,
        }
    }

    pub fn styled_target(
        &self,
        content: &Content,
        natural_height: Option<Pixels>,
        cx: &App,
    ) -> Frame {
        let mut frame = self.target(content, natural_height);
        let rem = self.scaled(16.);
        let radius = |path| styled_radius(cx, path, rem);
        let stage = content.stage();
        if let Some(radius) = radius(face_style(stage)) {
            let height = if stage.persistent() {
                frame.header
            } else {
                frame.height
            };
            frame.radius = radius.min(frame.width.min(height) / 2.);
        }
        if stage.panel()
            && let Some(radius) = radius(PANEL_STYLE)
        {
            let (_, panel) = self.parts(frame, frame.extent());
            let radius = radius.min(panel.size.width.min(panel.size.height) / 2.);
            frame.panel_top_radius = radius;
            frame.panel_bottom_radius = radius;
        }
        frame
    }

    pub fn parts(&self, frame: Frame, host: Size<Pixels>) -> (Bounds<Pixels>, Bounds<Pixels>) {
        let x = ((host.width - frame.width) / 2.).round();
        let inset = self
            .scaled(22.)
            .min((frame.width - px(1.)).max(px(0.)) / 2.);
        let h = frame.header.round();
        let y = frame.y.round() + self.shadow_headroom();
        let header = Bounds::new(point(x, y), size(frame.width.round(), h));
        let panel = Bounds::new(
            point(x + inset, y + h / 2.),
            size(
                (frame.width - inset * 2.).round(),
                (frame.height - h / 2.).round(),
            ),
        );
        (header, panel)
    }

    pub fn input(
        &self,
        frame: Frame,
        host: Size<Pixels>,
        persistent: bool,
        bridge: bool,
    ) -> Vec<Bounds<Pixels>> {
        let (header, panel) = self.parts(frame, host);
        let mut region = Vec::new();
        if persistent {
            if frame.height > frame.header + px(1.) {
                rounded_region(
                    panel,
                    frame.panel_top_radius,
                    frame.panel_bottom_radius,
                    &mut region,
                );
            }
            rounded_region(header, frame.radius, frame.radius, &mut region);
        } else {
            let rect = Bounds::new(header.origin, size(frame.width, frame.height));
            rounded_region(rect, frame.radius, frame.radius, &mut region);
        }
        let headroom = self.shadow_headroom();
        if bridge && header.origin.y > headroom {
            // Moving the header beneath a stationary pointer must not cancel hover.
            region.push(Bounds::new(
                point(header.origin.x, headroom),
                size(header.size.width, header.origin.y - headroom),
            ));
        }
        region
    }
}

/// Wayland has integer rectangles; the drop panel has square shoulders and
/// round bottom corners. Leave the transparent shoulders and corners to clients.
pub(in crate::gpui_shell) fn rounded_region(
    rect: Bounds<Pixels>,
    top: Pixels,
    bottom: Pixels,
    region: &mut Vec<Bounds<Pixels>>,
) {
    let width = rect.size.width.round().to_i32();
    let height = rect.size.height.round().to_i32();
    let radius = |r: Pixels| r.round().to_i32().clamp(0, width.min(height) / 2);
    let (top, bottom) = (radius(top), radius(bottom));
    let mut strip = |inset: i32, y: i32, h: i32| {
        if h > 0 {
            region.push(Bounds::new(
                rect.origin + point(px(inset as f32), px(y as f32)),
                size(px((width - 2 * inset) as f32), px(h as f32)),
            ));
        }
    };
    strip(0, top, height - top - bottom);
    for (r, reverse) in [(top, false), (bottom, true)] {
        let radius = r as f32;
        for y in 0..r {
            let dy = radius - y as f32 - 0.5;
            let inset = (radius - (radius * radius - dy * dy).sqrt()).round() as i32;
            strip(inset, if reverse { height - 1 - y } else { y }, 1);
        }
    }
}
