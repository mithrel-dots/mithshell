use std::{f32::consts::TAU, time::Instant};

use rune::{
    Align, Cx, El, ExclusiveZone, LineCap, OverlayInput, OverlayPlacement, Path, ScreenEdge, Shape,
    TextEdit, Tx,
};

use crate::{
    config::{VoiceAnimation, VoiceConfig},
    motion::Profile,
    rune_shell::{
        kit::Colors,
        layers,
        outputs::Output,
        styles::{self, BorderFade, Rgba, rgb},
        ui::{self, Frame, Me, State, Surface, View},
    },
    voice::{ORB_SIZE, SHADOW_SPACE, SharedState, VoiceState},
};

const KEY: &str = "ginkgo-voice";
const ORB: f32 = ORB_SIZE as f32;
const SHADOW: f32 = SHADOW_SPACE as f32;
const STATUS_SIZE: f32 = 22.;
const BODY_SIZE: f32 = 30.;
/// The longest transcript line, in digits.
const BODY_DIGITS: f32 = 36.;
const SIDE_PAD: f32 = 6.;
const OUTER_TEXT_PAD: f32 = 40.;
/// With the pill's vertical padding and border.
const HEIGHT: f32 = ORB + (2. + 1.) * 2.;

/// From the screen's edges to the surface, whose own edge leaves room for the shadow.
fn margin(config: VoiceConfig) -> f32 {
    config.margin.saturating_sub(SHADOW_SPACE) as f32
}

/// A slide paints across the gap to the screen's edge, so the surface covers it.
fn slide_space(config: VoiceConfig) -> f32 {
    match config.animation {
        VoiceAnimation::Slide => margin(config).max(0.),
        VoiceAnimation::Fade => 0.,
    }
}

fn placement(config: VoiceConfig) -> OverlayPlacement {
    OverlayPlacement::Edge {
        edge: if config.position.is_top() {
            ScreenEdge::Top
        } else {
            ScreenEdge::Bottom
        },
        margin: margin(config),
        align: if config.position.is_left() {
            Align::Start
        } else {
            Align::End
        },
        inset: margin(config) - slide_space(config),
    }
}

/// The transcript or error on one line.
fn body(state: &VoiceState) -> String {
    let breaks = [
        '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    state.body().replace(breaks, " ")
}

pub(super) struct Bubble {
    config: VoiceConfig,
    motion: (Profile, Profile),
    state: SharedState,
    border: BorderFade,
    clock: Instant,
    changed: Instant,
    from: f64,
    shown: bool,
}

impl Bubble {
    pub fn open(
        output: &Output,
        config: VoiceConfig,
        motion: (Profile, Profile),
        state: SharedState,
    ) -> Surface<Self> {
        // Fits any caption in a font with digits up to 0.7 em wide, so a new one never resizes it.
        let width = slide_space(config)
            + (SHADOW + 1. + SIDE_PAD) * 2.
            + ORB
            + SIDE_PAD
            + OUTER_TEXT_PAD
            + BODY_DIGITS * BODY_SIZE * 0.7;
        let width = width.min(output.size.0 - margin(config).max(0.));
        let size = (width, HEIGHT + SHADOW * 2.);
        let mut spec = layers::spec("mithshell-voice", &output.id, placement(config), size)
            .exclusive_zone(ExclusiveZone::None);
        spec.options.input = OverlayInput::None;
        let now = Instant::now();
        Surface::open(
            spec,
            Self {
                config,
                motion,
                state,
                border: BorderFade::default(),
                clock: now,
                changed: now,
                from: 0.,
                shown: true,
            },
        )
    }

    pub fn show(&mut self, shown: bool) {
        if self.shown != shown {
            let now = Instant::now();
            self.from = self.value(now);
            self.changed = now;
            self.shown = shown;
        }
    }

    fn profile(&self) -> Profile {
        if self.shown {
            self.motion.0
        } else {
            self.motion.1
        }
    }

    fn value(&self, now: Instant) -> f64 {
        let target = f64::from(self.shown);
        self.from + (target - self.from) * self.profile().progress(now - self.changed)
    }
}

fn surface_path(state: &VoiceState) -> String {
    format!("box.voice-surface.{}", state.phase_class())
}

impl View for Bubble {
    fn poll(&mut self, _: &mut Tx) -> Frame {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        state.tick((now - self.clock).as_secs_f64());
        let outline = Colors::from(&*styles::palette()).outline;
        let fading = self.border.step(&surface_path(&state), outline);
        let meter = state.spinning() || state.display_level > 0.001 || state.level > 0.001;
        if fading
            || meter && !ui::reduce_motion()
            || !self.profile().is_complete(now - self.changed)
        {
            Frame::Moving
        } else {
            Frame::Idle
        }
    }

    fn view(&self, _: &Me<Self>, _: &TextEdit, cx: &mut Cx<State>) -> El {
        let value = self.value(Instant::now()) as f32;
        let colors = Colors::from(&*styles::palette());
        let left = self.config.position.is_left();
        let state = self.state.lock().unwrap();
        let surface = surface_path(&state);
        let trailing = if left { "" } else { ".trailing" };
        let text_path = format!("{surface} box.voice-text{trailing}");

        let transcript = format!("{text_path} label.voice-transcript");
        let digit = rune::text::advance("0", styles::font(&transcript, BODY_SIZE));
        let body = body(&state);
        let text = rune::col()
            .shrink()
            .gap(4.)
            .pl(if left { SIDE_PAD } else { OUTER_TEXT_PAD })
            .pr(if left { OUTER_TEXT_PAD } else { SIDE_PAD })
            .child(
                styles::text(
                    &format!("{text_path} label.voice-status"),
                    state.status(),
                    STATUS_SIZE,
                )
                .truncate(),
            )
            .children((!body.is_empty()).then(|| {
                styles::text(&transcript, body, BODY_SIZE)
                    .truncate_head()
                    .align(if left { Align::Start } else { Align::End })
                    .max_w(digit * BODY_DIGITS)
            }));
        let spin = state
            .spinning()
            .then_some((state.phase * 0.9).fract() as f32 * TAU);
        let orb = orb(
            styles::foreground(&format!("{surface} widget.voice-orb"), colors.primary),
            state.display_level as f32,
            spin,
        );

        let border = self.border.color().unwrap_or(colors.outline);
        let pill = rune::row()
            .key(KEY)
            .role("status")
            .h(HEIGHT)
            .items_center()
            .shrink()
            .px(SIDE_PAD)
            .radius(HEIGHT / 2.)
            .border(1., border.into())
            .border_layout();
        let pill = styles::apply(&surface, pill);
        let width = pill.vis.border_width();
        let pill = pill.border(width, border.into());
        let (pill, near, far) = if left {
            (pill.child(orb).child(text), slide_space(self.config), 0.)
        } else {
            (
                pill.child(text.items_end()).child(orb),
                0.,
                slide_space(self.config),
            )
        };
        let bubble = rune::row()
            .w_full()
            .h_full()
            .py(SHADOW)
            .pl(SHADOW + near)
            .pr(SHADOW + far)
            .child(pill);
        let bubble = if left { bubble } else { bubble.justify_end() };
        match self.config.animation {
            VoiceAnimation::Fade => bubble.layer_opacity(value),
            VoiceAnimation::Slide => {
                let size = cx.layout_size(KEY).map_or(cx.window_size().0, |[w, _]| w);
                let distance = (size + SHADOW * 2. + margin(self.config)) * (1. - value);
                bubble.offset(if left { -distance } else { distance }, 0.)
            }
        }
    }
}

fn orb(accent: Rgba, level: f32, spin: Option<f32>) -> El {
    rune::el()
        .size(ORB, ORB)
        .a11y_hidden()
        // Its circles grow by fractions of a pixel.
        .pixel_snap(false)
        .shape_with(move |_, _| {
            let radius = ORB / 2.;
            let core = radius * 0.46;
            let disc = |shape: Shape, offset: f32, r: f32, color: Rgba| {
                let corner = radius - offset - r;
                shape.rounded_rect([corner, corner, r * 2., r * 2.], r, color.into())
            };
            let halo = (radius - core) * level.clamp(0., 1.);
            let shape = disc(Shape::new(), 0., core + halo, accent.alpha(0.16));
            let shape = disc(shape, 0., core + halo * 0.55, accent.alpha(0.22));
            let ring = |from, to| Path::arc([radius; 2], core + radius * 0.12, from, to);
            let (path, alpha) = match spin {
                Some(angle) => (ring(angle, angle + TAU * 0.3), 0.9),
                None => (ring(0., TAU).close(), 0.45),
            };
            let width = radius * 0.047;
            let shape = shape.stroke_path(&path, width, LineCap::Round, accent.alpha(alpha).into());
            // Rune's radial gradients have one center. Nested discs offset the highlight.
            (0..=24).fold(shape, |shape, step| {
                let t = step as f32 / 24.;
                let color = accent.mix(rgb(0xffffff), 0.35 * t);
                disc(shape, core * 0.35 * t, core * (1. - 0.9 * t), color)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VoicePosition::*;

    #[test]
    fn each_corner_keeps_the_pill_at_its_margin_with_room_for_the_shadow() {
        for (position, edge, align) in [
            (TopLeft, ScreenEdge::Top, Align::Start),
            (TopRight, ScreenEdge::Top, Align::End),
            (BottomLeft, ScreenEdge::Bottom, Align::Start),
            (BottomRight, ScreenEdge::Bottom, Align::End),
        ] {
            let config = VoiceConfig {
                position,
                ..Default::default()
            };
            let expected = OverlayPlacement::Edge {
                edge,
                margin: -12.,
                align,
                inset: -12.,
            };
            assert_eq!(placement(config), expected);
        }
    }

    #[test]
    fn slide_can_paint_between_the_configured_margin_and_screen_edge() {
        let config = VoiceConfig {
            position: BottomRight,
            animation: VoiceAnimation::Slide,
            margin: 60,
            ..Default::default()
        };
        let expected = OverlayPlacement::Edge {
            edge: ScreenEdge::Bottom,
            margin: 36.,
            align: Align::End,
            inset: 0.,
        };
        assert_eq!(placement(config), expected);
        assert_eq!(slide_space(config), 36.);
    }

    #[test]
    fn public_caption_is_one_line_and_prefers_the_capture_error() {
        let mut state = VoiceState::default();
        state.connected = true;
        state.recording = true;
        state.text = "first\nsecond\u{2028}third".into();
        assert_eq!(state.status(), "Listening");
        assert_eq!(body(&state), "first second third");
        state.capture_state = "error".into();
        state.capture_error = Some("fixture\rfailure".into());
        assert_eq!(surface_path(&state), "box.voice-surface.failed");
        assert_eq!(state.status(), "Capture failed");
        assert_eq!(body(&state), "fixture failure");
    }
}
