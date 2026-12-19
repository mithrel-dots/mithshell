use std::time::{Duration, Instant};

use rune::{El, LiveRev, Shape, ShapeGradient};

use crate::{
    config::{BatteryConfig, BatteryOrientation},
    media::VisualizerLevels,
    rune_shell::{
        kit::Colors,
        styles::{Rgba, rgb},
    },
};

fn battery_hue(percent: u8) -> Rgba {
    let stops = [0xf2291f, 0xff8c00, 0xffdb1f, 0x33bf57].map(rgb);
    if percent >= 100 {
        return stops[3];
    }
    let position = f32::from(percent.min(100)) * 0.03;
    let i = (position as usize).min(2);
    stops[i].mix(stops[i + 1], position - i as f32)
}

fn cycles(length: f32, depth: f32) -> f32 {
    if length >= depth { 3.4 } else { 1. }
}

fn boundary(along: f32, length: f32, depth: f32, percent: u8, phase: f32) -> f32 {
    let base = depth * (1. - f32::from(percent.min(100)) / 100.);
    let amplitude = (length.min(depth) * 0.04)
        .min(base * 0.65)
        .min((depth - base) * 0.65);
    let turns = along / length * cycles(length, depth);
    base + amplitude * (turns * std::f32::consts::TAU + phase).sin()
}

/// The liquid behind a pill, which clips it to its own shape. `epoch` starts the wave and
/// each bump of `frame` moves it; without one it stands still.
pub(super) fn battery(
    percent: u8,
    config: BatteryConfig,
    accent: Rgba,
    epoch: Option<Instant>,
    frame: &LiveRev,
) -> El {
    rune::el()
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .a11y_hidden()
        .shape_with_live(frame, move |[w, h], _, shape| {
            if percent == 0 || w < 1. || h < 1. {
                return shape;
            }
            let vertical = config.orientation == BatteryOrientation::Vertical;
            let (length, depth) = if vertical { (h, w) } else { (w, h) };
            let point = |x: f32, y: f32| if vertical { [w - y, x] } else { [x, y] };
            let hue = battery_hue(percent);
            let wash = if config.tint {
                ShapeGradient::linear_angle(
                    120_f32.to_radians(),
                    [
                        (0., accent.mix(hue, 0.55).alpha(0.16).into()),
                        (1., hue.alpha(0.23).into()),
                    ],
                )
            } else {
                ShapeGradient::vertical(hue.into(), hue.into())
            };
            if percent >= 100 {
                return shape.fill_gradient([[0., 0.], [w, 0.], [w, h], [0., h]], wash);
            }
            let phase = epoch.map_or(0., |epoch| epoch.elapsed().as_secs_f32() * 1.4);
            // Straight runs this short stay within a thirtieth of a pixel of the sine.
            let steps = (cycles(length, depth) * 24.).ceil() as usize;
            let crest: Vec<_> = (0..=steps)
                .map(|i| {
                    let along = length * (i as f32 / steps as f32);
                    point(along, boundary(along, length, depth, percent, phase))
                })
                .collect();
            let mut liquid = crest.clone();
            liquid.extend([point(length, depth), point(0., depth)]);
            let fade = (f32::from(percent.min(100 - percent)) / 5.).min(1.);
            let line = if config.tint {
                accent.mix(hue, 0.65).alpha(0.65 * fade)
            } else {
                hue.mix(rgb(0xffffff), 0.25).alpha(fade)
            };
            shape
                .fill_gradient(liquid, wash)
                .stroke(crest, h / 32., line.into())
        })
}

pub(super) fn spectrum(levels: VisualizerLevels, reveal: f32, colors: Colors, scale: f32) -> El {
    let width = 31. * scale;
    let bars = rune::el()
        .size(width, 18. * scale)
        .shape_with(move |[w, h], _| {
            let gap = w / (levels.len() as f32 * 2.2);
            let stroke = gap * 0.72;
            let color = colors.primary.alpha(0.82 * 0.72).into();
            levels
                .iter()
                .enumerate()
                .fold(Shape::new(), |shape, (i, level)| {
                    let height = h * (0.12 + 0.67 * f32::from((*level).min(100)) / 100.);
                    let x = gap * (1. + 2. * i as f32) - stroke / 2.;
                    shape.rounded_rect([x, (h - height) / 2., stroke, height], stroke / 2., color)
                })
        });
    rune::row()
        .w(width * reveal)
        .clip_x()
        .items_center()
        .a11y_hidden()
        .child(bars)
}

pub(in crate::rune_shell) fn weather_icon(
    condition: crate::state::WeatherCondition,
    side: f32,
    colors: Colors,
) -> El {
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
    rune::el()
        .size(side, side)
        .a11y_hidden()
        .shape_with(move |[w, h], _| {
            let cell = w.min(h) / 8.;
            let mut shape = Shape::new();
            for (y, row) in rows.iter().enumerate() {
                for (x, b) in row.iter().enumerate() {
                    let color = match b {
                        b'1' => colors.tertiary,
                        b'2' => colors.muted,
                        b'3' => colors.outline,
                        b'4' => colors.primary,
                        _ => continue,
                    };
                    shape = shape.rect(
                        [cell * x as f32, cell * y as f32, cell.ceil(), cell.ceil()],
                        color.into(),
                    );
                }
            }
            shape
        })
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
