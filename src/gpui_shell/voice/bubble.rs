use std::{f32::consts::TAU, time::Instant};

use gpui::{
    App, Bounds, BoxShadow, Context, FontWeight, LineCap, PathBuilder, PathStyle, Pixels, Rgba,
    Role, SharedString, Size, StrokeOptions, Task, TextStyle, Window, WindowBackgroundAppearance,
    WindowBounds, WindowHandle, WindowKind, WindowOptions, WindowTextSystem, canvas, div, fill,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    outline, point,
    prelude::*,
    px, rgb, size,
};

use super::Colors;
use crate::{
    config::{VoiceAnimation, VoiceConfig},
    gpui_shell::styles,
    motion::Profile,
    voice::{ORB_SIZE, SHADOW_SPACE, SharedState, VoiceState},
};

const ORB: f32 = ORB_SIZE as f32;
const SHADOW: f32 = SHADOW_SPACE as f32;
const STATUS_SIZE: f32 = 22.;
const BODY_SIZE: f32 = 30.;
const SIDE_PAD: f32 = 6.;
const OUTER_TEXT_PAD: f32 = 40.;

fn layer(config: VoiceConfig, slide_space: Pixels) -> LayerShellOptions {
    let vertical = if config.position.is_top() {
        Anchor::TOP
    } else {
        Anchor::BOTTOM
    };
    let horizontal = if config.position.is_left() {
        Anchor::LEFT
    } else {
        Anchor::RIGHT
    };
    let anchor = vertical | horizontal;
    let margin = px(config.margin.saturating_sub(SHADOW_SPACE) as f32);
    let inset = |edge| {
        if edge == horizontal {
            margin - slide_space
        } else if edge == vertical {
            margin
        } else {
            px(0.)
        }
    };
    LayerShellOptions {
        namespace: "mithshell-voice".into(),
        layer: Layer::Top,
        anchor,
        margin: Some((
            inset(Anchor::TOP),
            inset(Anchor::RIGHT),
            inset(Anchor::BOTTOM),
            inset(Anchor::LEFT),
        )),
        exclusive_zone: Some(px(0.)),
        keyboard_interactivity: KeyboardInteractivity::None,
        ..Default::default()
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Caption {
    status: &'static str,
    body: SharedString,
    phase: &'static str,
}

impl From<&VoiceState> for Caption {
    fn from(s: &VoiceState) -> Self {
        Self {
            status: s.status(),
            body: s
                .body()
                .replace(
                    [
                        '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
                    ],
                    " ",
                )
                .into(),
            phase: s.phase_class(),
        }
    }
}

impl Caption {
    fn size(
        &self,
        text: &WindowTextSystem,
        status_font: &'static str,
        reserve_transcript: bool,
    ) -> Size<Pixels> {
        let width = |value: SharedString, font_size, style: &TextStyle| {
            let run = style.to_run(value.len());
            text.layout_line(value, px(font_size), &[run], None).width
        };
        let mono = TextStyle {
            font_family: status_font.into(),
            font_weight: FontWeight::BOLD,
            ..Default::default()
        };
        let regular = TextStyle::default();
        let status = width(self.status.into(), STATUS_SIZE, &mono);
        let max_body = width("0".into(), BODY_SIZE, &regular) * 36.;
        let body = if reserve_transcript {
            max_body
        } else {
            width(self.body.clone(), BODY_SIZE, &regular).min(max_body)
        };
        let chrome = ORB + (SHADOW + SIDE_PAD + 1.) * 2. + SIDE_PAD + OUTER_TEXT_PAD;
        size(
            px(chrome) + status.max(body).ceil(),
            px(ORB + (SHADOW + 2. + 1.) * 2.),
        )
    }
}

pub(super) struct Bubble {
    config: VoiceConfig,
    motion: (Profile, Profile),
    colors: Colors,
    border_transition: styles::ColorTransition,
    state: SharedState,
    caption: Caption,
    status_font: &'static str,
    size: Size<Pixels>,
    slide_space: Pixels,
    clock: Instant,
    changed: Instant,
    from: f64,
    shown: bool,
    close_task: Option<Task<()>>,
}

impl Bubble {
    pub(super) fn open(
        cx: &mut App,
        config: VoiceConfig,
        motion: (Profile, Profile),
        colors: Colors,
        state: SharedState,
        caption: Caption,
    ) -> anyhow::Result<WindowHandle<Self>> {
        let fonts = cx.text_system().all_font_names();
        let status_font = ["Monocraft", "JetBrainsMono Nerd Font"]
            .into_iter()
            .find(|name| fonts.iter().any(|font| font == name))
            .unwrap_or("monospace");
        let text = WindowTextSystem::new(cx.text_system().clone());
        let mut size = caption.size(&text, status_font, false);
        let mut backing = caption.size(&text, status_font, true);
        // Layer margins are immutable in GPUI. Include the visible gap to the
        // screen edge so a slide can paint across it, even with a large margin.
        let slide_space = if config.animation == VoiceAnimation::Slide {
            let widest = cx
                .displays()
                .iter()
                .map(|d| d.bounds().size.width)
                .max()
                .unwrap_or_default();
            px(config.margin.saturating_sub(SHADOW_SPACE).max(0) as f32).min(widest)
        } else {
            px(0.)
        };
        size.width += slide_space;
        backing.width += slide_space;
        if let Some(display) = cx.primary_display() {
            backing = backing.min(&display.bounds().size);
        }
        let now = Instant::now();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    backing,
                ))),
                kind: WindowKind::LayerShell(layer(config, slide_space)),
                window_background: WindowBackgroundAppearance::Transparent,
                app_id: Some("mithshell".into()),
                titlebar: None,
                focus: false,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            move |window, cx| {
                window.set_input_region(Some(&[]));
                cx.new(|_| Self {
                    config,
                    motion,
                    colors,
                    border_transition: Default::default(),
                    state,
                    caption,
                    status_font,
                    size,
                    slide_space,
                    clock: now,
                    changed: now,
                    from: 0.,
                    shown: true,
                    close_task: None,
                })
            },
        )
    }

    fn profile(&self) -> Profile {
        if self.shown {
            self.motion.0
        } else {
            self.motion.1
        }
    }

    fn value(&self, now: Instant) -> f32 {
        let target = if self.shown { 1. } else { 0. };
        (self.from + (target - self.from) * self.profile().progress(now - self.changed)) as f32
    }

    pub(super) fn update(
        &mut self,
        shown: bool,
        caption: &Caption,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shown != shown {
            let now = Instant::now();
            self.from = f64::from(self.value(now));
            self.changed = now;
            self.shown = shown;
            self.close_task = None;
            if !shown {
                let duration = self.profile().duration;
                if duration.is_zero() {
                    window.remove_window();
                    return;
                }
                // Unmap even if the compositor stops sending frame callbacks.
                self.close_task = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(duration).await;
                    let _ = this.update_in(cx, |view, w, _| {
                        if !view.shown {
                            w.remove_window();
                        }
                    });
                }));
            }
        }
        self.colors = colors;
        if self.caption != *caption {
            self.size = caption.size(window.text_system(), self.status_font, false);
            self.size.width += self.slide_space;
            self.caption.clone_from(caption);
        }
        cx.notify();
    }
}

impl Render for Bubble {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        let value = self.value(now);
        let mut s = self.state.lock().unwrap();
        s.tick((now - self.clock).as_secs_f64());
        let level = s.display_level as f32;
        let spin = s.spinning().then_some((s.phase * 0.9).fract() as f32 * TAU);
        if !self.profile().is_complete(now - self.changed)
            || (!cx.reduce_motion() && (spin.is_some() || level > 0.001 || s.level > 0.001))
        {
            window.request_animation_frame();
        }
        drop(s);

        let colors = self.colors;
        let accent = match self.caption.phase {
            "recording" | "failed" => colors.error,
            "saved" => colors.tertiary,
            "canceled" => colors.muted,
            _ => colors.primary,
        };
        let border = match self.caption.phase {
            "failed" => accent.opacity(0.8),
            "canceled" => colors.outline.opacity(0.4),
            _ => accent.opacity(0.55),
        };
        let surface = format!("box.voice-surface.{}", self.caption.phase);
        let left = self.config.position.is_left();
        let trailing = if left { "" } else { ".trailing" };
        let text_path = format!("{surface} box.voice-text{trailing}");
        let orb_color = styles::foreground(cx, &format!("{surface} widget.voice-orb"), accent);
        let text = div()
            .flex()
            .flex_col()
            .min_w_0()
            .flex_1()
            .gap(px(4.))
            .pl(px(if left { SIDE_PAD } else { OUTER_TEXT_PAD }))
            .pr(px(if left { OUTER_TEXT_PAD } else { SIDE_PAD }))
            .when(!left, |text| text.text_right())
            .child(
                div()
                    .truncate()
                    .font_family(self.status_font)
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(STATUS_SIZE))
                    .text_color(accent)
                    .map(|d| styles::apply(cx, &format!("{text_path} label.voice-status"), d))
                    .child(self.caption.status),
            )
            .when(!self.caption.body.is_empty(), |text| {
                text.child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_start()
                        .font_family(TextStyle::default().font_family)
                        .text_size(px(BODY_SIZE))
                        .text_color(colors.text)
                        .map(|d| {
                            styles::apply(cx, &format!("{text_path} label.voice-transcript"), d)
                        })
                        .child(self.caption.body.clone()),
                )
            });
        let pill = div()
            .id("ginkgo-voice")
            .role(Role::Status)
            .size_full()
            .flex()
            .items_center()
            .when(!left, |p| p.flex_row_reverse())
            .px(px(SIDE_PAD))
            .py(px(2.))
            .rounded_full()
            .border_1()
            .border_color(border)
            .bg(colors.surface.opacity(0.97))
            .shadow(vec![
                BoxShadow::new(px(0.), px(16.), rgb(0).opacity(0.55).into()).blur_radius(px(38.)),
                BoxShadow::new(px(0.), px(1.), rgb(0xffffff).opacity(0.045).into()).inset(),
            ])
            .map(|d| styles::paint_border(cx, window, &surface, d, &mut self.border_transition))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| paint_orb(bounds, orb_color, level, spin, window),
                )
                .size(px(ORB))
                .flex_none(),
            )
            .child(text);
        let size = self.size.min(&window.viewport_size());
        let bubble = div()
            .w(size.width)
            .h(size.height)
            .flex_none()
            .p(px(SHADOW))
            .when(self.config.animation == VoiceAnimation::Fade, |s| {
                s.opacity(value)
            })
            .when(self.config.animation == VoiceAnimation::Slide, |s| {
                let margin = px(self.config.margin.saturating_sub(SHADOW_SPACE) as f32);
                let distance = (self.size.width - self.slide_space + margin) * (1. - value);
                if left {
                    s.pl(px(SHADOW) + self.slide_space)
                        .relative()
                        .left(-distance)
                } else {
                    s.pr(px(SHADOW) + self.slide_space)
                        .relative()
                        .left(distance)
                }
            })
            .child(pill);
        div()
            .size_full()
            .flex()
            .when(!left, |root| root.justify_end())
            .child(bubble)
    }
}

fn paint_orb(
    bounds: Bounds<Pixels>,
    accent: Rgba,
    level: f32,
    spin: Option<f32>,
    window: &mut Window,
) {
    let center = bounds.center();
    let radius = bounds.size.width.min(bounds.size.height) / 2.;
    let core = radius * 0.46;
    let circle = |center, r| Bounds::new(center - point(r, r), size(r * 2., r * 2.));
    for (weight, alpha) in [(1., 0.16), (0.55, 0.22)] {
        let r = core + (radius - core) * level.clamp(0., 1.) * weight;
        window.paint_quad(fill(circle(center, r), accent.opacity(alpha)).corner_radii(r));
    }
    let ring = core + radius * 0.12;
    let stroke = radius * 0.047;
    if let Some(angle) = spin {
        let on_ring = |a: f32| center + point(ring * a.cos(), ring * a.sin());
        let mut path = PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
            line_width: stroke.into(),
            line_cap: LineCap::Round,
            ..Default::default()
        }));
        path.move_to(on_ring(angle));
        path.arc_to(
            point(ring, ring),
            px(0.),
            false,
            true,
            on_ring(angle + TAU * 0.3),
        );
        if let Ok(path) = path.build() {
            window.paint_path(path, accent.opacity(0.9));
        }
    } else {
        let r = ring + stroke / 2.;
        window.paint_quad(
            outline(circle(center, r), accent.opacity(0.45), Default::default())
                .corner_radii(r)
                .border_widths(stroke),
        );
    }
    // GPUI has no radial brush. These nested discs follow GTK's offset highlight.
    for step in 0..=24 {
        let t = step as f32 / 24.;
        let r = core * (1. - 0.9 * t);
        let offset = core * (0.35 * t);
        let color = accent.blend(rgb(0xffffff).opacity(0.35 * t));
        window.paint_quad(fill(circle(center - point(offset, offset), r), color).corner_radii(r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VoicePosition::*;

    #[test]
    fn passive_layer_reserves_no_space_and_honors_each_corner() {
        for (position, anchor, margins) in [
            (TopLeft, Anchor::TOP | Anchor::LEFT, (-12., 0., 0., -12.)),
            (TopRight, Anchor::TOP | Anchor::RIGHT, (-12., -12., 0., 0.)),
            (
                BottomLeft,
                Anchor::BOTTOM | Anchor::LEFT,
                (0., 0., -12., -12.),
            ),
            (
                BottomRight,
                Anchor::BOTTOM | Anchor::RIGHT,
                (0., -12., -12., 0.),
            ),
        ] {
            let layer = layer(
                VoiceConfig {
                    position,
                    ..Default::default()
                },
                px(0.),
            );
            assert_eq!(layer.namespace, "mithshell-voice");
            assert_eq!(layer.layer, Layer::Top);
            assert_eq!(layer.keyboard_interactivity, KeyboardInteractivity::None);
            assert_eq!(layer.exclusive_zone, Some(px(0.)));
            assert_eq!(layer.anchor, anchor);
            assert_eq!(
                layer.margin,
                Some((px(margins.0), px(margins.1), px(margins.2), px(margins.3)))
            );
        }
    }

    #[test]
    fn public_caption_is_one_line_and_prefers_the_capture_error() {
        let mut state = VoiceState {
            connected: true,
            recording: true,
            text: "first\nsecond\u{2028}third".into(),
            details: "private processing and session IDs".into(),
            ..Default::default()
        };
        let caption = Caption::from(&state);
        assert_eq!(caption.status, "Listening");
        assert_eq!(caption.body.as_ref(), "first second third");
        state.capture_state = "error".into();
        state.capture_error = Some("fixture\rfailure".into());
        let caption = Caption::from(&state);
        assert_eq!(caption.phase, "failed");
        assert_eq!(caption.status, "Capture failed");
        assert_eq!(caption.body.as_ref(), "fixture failure");
    }

    #[test]
    fn slide_can_paint_between_the_configured_margin_and_screen_edge() {
        let layer = layer(
            VoiceConfig {
                position: BottomRight,
                animation: VoiceAnimation::Slide,
                margin: 60,
                ..Default::default()
            },
            px(36.),
        );
        assert_eq!(layer.margin, Some((px(0.), px(0.), px(36.), px(0.))));
    }
}
