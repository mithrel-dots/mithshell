use super::*;
use crate::{
    config::{BatteryConfig, BatteryOrientation},
    media::VisualizerLevels,
};
use gpui::{Background, PathBuilder, Rgba, canvas, fill, linear_color_stop, linear_gradient, rgb};

fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.,
    }
}

fn battery_hue(percent: u8) -> Rgba {
    let stops = [0xf2291f, 0xff8c00, 0xffdb1f, 0x33bf57].map(rgb);
    if percent >= 100 {
        return stops[3];
    }
    let position = f32::from(percent.min(100)) * 0.03;
    let i = (position as usize).min(2);
    mix(stops[i], stops[i + 1], position - i as f32)
}

fn boundary(along: f32, length: f32, depth: f32, percent: u8, phase: f32) -> f32 {
    let base = depth * (1. - f32::from(percent.min(100)) / 100.);
    let amplitude = (length.min(depth) * 0.04)
        .min(base * 0.65)
        .min((depth - base) * 0.65);
    let cycles = if length >= depth { 3.4 } else { 1. };
    base + amplitude * (along / length * std::f32::consts::TAU * cycles + phase).sin()
}

fn capsule_inset(along: f32, length: f32, radius: f32) -> f32 {
    let edge = (radius - along.min(length - along)).max(0.);
    radius - (radius * radius - edge * edge).max(0.).sqrt()
}

pub(super) fn battery(
    percent: u8,
    config: BatteryConfig,
    accent: Rgba,
    phase: f32,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            if percent == 0 || w < 1. || h < 1. {
                return;
            }
            let vertical = config.orientation == BatteryOrientation::Vertical;
            let (length, depth) = if vertical { (h, w) } else { (w, h) };
            let radius = w.min(h) * 0.5;
            let point_at = |x: f32, y: f32| {
                bounds.origin
                    + if vertical {
                        point(px(w - y), px(x))
                    } else {
                        point(px(x), px(y))
                    }
            };
            let hue = battery_hue(percent);
            let wash: Background = if config.tint {
                linear_gradient(
                    120.,
                    linear_color_stop(mix(accent, hue, 0.55).opacity(0.16), 0.),
                    linear_color_stop(hue.opacity(0.23), 1.),
                )
            } else {
                hue.into()
            };
            if percent >= 100 {
                window.paint_quad(fill(bounds, wash).corner_radii(px(radius)));
                return;
            }
            // GPUI content masks are rectangular; intersect both sides of the
            // liquid with the capsule, including for a vertical charge divider.
            let mut liquid = PathBuilder::fill();
            let mut crest = PathBuilder::stroke(px(h / 32.));
            let steps = length.ceil() as usize;
            let step = |i| length * (i as f32 / steps as f32);
            let mut drawing = false;
            for i in 0..=steps {
                let along = step(i);
                let edge = capsule_inset(along, length, radius);
                let level = boundary(along, length, depth, percent, phase);
                let p = point_at(along, level.clamp(edge, (depth - edge).max(edge)));
                if i == 0 {
                    liquid.move_to(p);
                } else {
                    liquid.line_to(p);
                }
                let visible = (edge..=depth - edge).contains(&level);
                if visible {
                    if drawing {
                        crest.line_to(p);
                    } else {
                        crest.move_to(p);
                    }
                }
                drawing = visible;
            }
            for i in (0..=steps).rev() {
                let along = step(i);
                liquid.line_to(point_at(
                    along,
                    depth - capsule_inset(along, length, radius),
                ));
            }
            liquid.close();
            if let Ok(path) = liquid.build() {
                window.paint_path(path, wash);
            }
            let fade = (f32::from(percent.min(100 - percent)) / 5.).min(1.);
            let line = if config.tint {
                mix(accent, hue, 0.65).opacity(0.65 * fade)
            } else {
                mix(hue, rgb(0xffffff), 0.25).opacity(fade)
            };
            if let Ok(path) = crest.build() {
                window.paint_path(path, line);
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}

pub(super) fn spectrum(levels: VisualizerLevels, reveal: f32, colors: Colors, scale: f32) -> Div {
    let width = px(31. * scale);
    let bars = canvas(
        |_, _, _| (),
        move |b, _, w, _| {
            let gap = b.size.width / (levels.len() as f32 * 2.2);
            for (i, level) in levels.iter().enumerate() {
                let height = b.size.height * (0.12 + 0.67 * f32::from((*level).min(100)) / 100.);
                let stroke = gap * 0.72;
                let pos = b.origin
                    + point(
                        gap * (1. + 2. * i as f32) - stroke / 2.,
                        (b.size.height - height) / 2.,
                    );
                w.paint_quad(
                    fill(
                        Bounds::new(pos, size(stroke, height)),
                        colors.primary.opacity(0.82 * 0.72),
                    )
                    .corner_radii(stroke / 2.),
                );
            }
        },
    )
    .w(width)
    .h(px(18. * scale))
    .flex_none();
    div()
        .w(width * reveal)
        .overflow_hidden()
        .flex()
        .items_center()
        .flex_none()
        .child(bars)
}

pub(in crate::gpui_shell) fn weather_icon(
    condition: crate::state::WeatherCondition,
    side: Pixels,
    colors: Colors,
) -> impl IntoElement {
    use crate::state::WeatherCondition::*;
    // GTK's 8×8 forecast tiles. Each ink indexes a palette role, so switching
    // palettes recolors every day, including stale/cached forecasts.
    let rows: [&[u8; 8]; 8] = match condition {
        Clear => [
            b"..1..1..",
            b"...11...",
            b"1.1111.1",
            b".111111.",
            b".111111.",
            b"1.1111.1",
            b"...11...",
            b"..1..1..",
        ],
        PartlyCloudy => [
            b".11.....",
            b"1111....",
            b".11..22.",
            b"...22222",
            b"..222222",
            b".222222.",
            b"........",
            b"........",
        ],
        Cloudy => [
            b"........",
            b"..222...",
            b".22222..",
            b"22222222",
            b"22222222",
            b".222222.",
            b"........",
            b"........",
        ],
        Fog => [
            b"........",
            b".33333..",
            b"3333333.",
            b"........",
            b"3333333.",
            b".33333..",
            b"3333333.",
            b"........",
        ],
        Drizzle => [
            b"..222...",
            b".22222..",
            b"22222222",
            b".222222.",
            b"..4.4.4.",
            b"...4.4..",
            b"........",
            b"........",
        ],
        Rain => [
            b"..222...",
            b".22222..",
            b"22222222",
            b".222222.",
            b".4.4.4.4",
            b"4.4.4.4.",
            b".4.4.4.4",
            b"........",
        ],
        Sleet => [
            b"..222...",
            b".22222..",
            b"22222222",
            b".222222.",
            b".4.1.4.1",
            b"..1.4.1.",
            b".1.4.1.4",
            b"........",
        ],
        Snow => [
            b"..222...",
            b".22222..",
            b"22222222",
            b".222222.",
            b".1.1.1.1",
            b"..1.1.1.",
            b".1.1.1.1",
            b"........",
        ],
        Thunder => [
            b"..222...",
            b".22222..",
            b"22222222",
            b".222222.",
            b"...11...",
            b"..11....",
            b"...11...",
            b"....1...",
        ],
        Wind => [
            b"........",
            b".33333..",
            b"......3.",
            b"333333..",
            b"...3....",
            b".333333.",
            b"........",
            b"........",
        ],
        Unknown => [
            b"..333...",
            b".3...3..",
            b".....3..",
            b"...33...",
            b"...3....",
            b"........",
            b"...3....",
            b"........",
        ],
    };
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let cell = bounds.size.width.min(bounds.size.height) / 8.;
            for (y, row) in rows.iter().enumerate() {
                for (x, b) in row.iter().enumerate() {
                    let color = match b {
                        b'1' => colors.tertiary,
                        b'2' => colors.muted,
                        b'3' => colors.outline,
                        b'4' => colors.primary,
                        _ => continue,
                    };
                    window.paint_quad(fill(
                        Bounds::new(
                            bounds.origin + point(cell * x as f32, cell * y as f32),
                            size(cell.ceil(), cell.ceil()),
                        ),
                        color,
                    ));
                }
            }
        },
    )
    .size(side)
    .flex_none()
}

pub(super) struct Reveal {
    start: Instant,
    duration: Duration,
    from: f32,
    pub target: bool,
}

impl Reveal {
    pub fn new(shown: bool) -> Self {
        Self {
            start: Instant::now(),
            duration: Duration::ZERO,
            from: f32::from(shown),
            target: shown,
        }
    }

    pub fn set(&mut self, target: bool, now: Instant, duration: Duration) {
        if self.target != target {
            self.from = self.amount(now);
            self.target = target;
            self.start = now;
            self.duration = duration;
        }
    }

    pub fn amount(&self, now: Instant) -> f32 {
        if self.duration.is_zero() {
            return f32::from(self.target);
        }
        let t = (now.saturating_duration_since(self.start).as_secs_f32()
            / self.duration.as_secs_f32())
        .min(1.);
        self.from + (f32::from(self.target) - self.from) * (1. - (1. - t).powi(3))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquid_matches_both_charge_endpoints_and_stays_within_the_header() {
        for (length, depth) in [(224., 32.), (32., 224.)] {
            for x in 0..=32 {
                let x = length * x as f32 / 32.;
                assert_eq!(boundary(x, length, depth, 0, 4.), depth);
                assert_eq!(boundary(x, length, depth, 100, 4.), 0.);
                assert!((0. ..=depth * 0.02).contains(&boundary(x, length, depth, 99, 2.)));
                assert!((0. ..=16.).contains(&capsule_inset(x, length, 16.)));
            }
        }
        assert_eq!(battery_hue(100), rgb(0x33bf57));
    }

    #[test]
    fn audio_reveal_reverses_without_snapping_and_respects_disabled_motion() {
        let now = Instant::now();
        let duration = Duration::from_millis(280);
        let mut reveal = Reveal::new(false);
        reveal.set(true, now, duration);
        let mid = now + duration / 2;
        let partial = reveal.amount(mid);
        assert!(partial > 0. && partial < 1.);
        reveal.set(false, mid, duration);
        assert_eq!(reveal.amount(mid), partial);
        assert_eq!(reveal.amount(mid + duration), 0.);
        reveal.set(true, mid + duration, Duration::ZERO);
        assert_eq!(reveal.amount(mid + duration), 1.);
    }
}
