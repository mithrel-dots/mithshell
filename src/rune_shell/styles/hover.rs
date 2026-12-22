use std::time::{Duration, Instant};

use rune::{Curve, Easing, El};

use super::{Rgba, paint};
use crate::rune_shell::ui;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Property {
    Background,
    Border,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Timing {
    duration: Duration,
    linear: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Transition {
    property: Option<Property>,
    timing: Timing,
}

impl Transition {
    pub fn parse(value: &str) -> Option<Self> {
        if value == "none" {
            return Some(Self {
                property: None,
                timing: Timing::default(),
            });
        }
        let mut entries = value.split(',').map(str::trim);
        let (property, time) = entries.next()?.split_once(char::is_whitespace)?;
        let property = match property {
            "background-color" => Some(Property::Background),
            "border-color" => Some(Property::Border),
            "all" => None,
            _ => return None,
        };
        let timing = Self::parse_timing(time)?;
        let Some(border) = entries.next() else {
            return Some(Self { property, timing });
        };
        let (border_property, border_time) = border.split_once(char::is_whitespace)?;
        let (shadow_property, shadow_time) = entries.next()?.split_once(char::is_whitespace)?;
        // The shipped pill's outset-first and inset-first shadow lists snap
        // in GTK. Its unchanged solid background needs no separate tween.
        (property == Some(Property::Background)
            && border_property == "border-color"
            && shadow_property == "box-shadow"
            && Self::parse_timing(border_time)? == timing
            && Self::parse_timing(shadow_time)? == timing
            && entries.next().is_none())
        .then_some(Self {
            property: None,
            timing,
        })
    }

    fn parse_timing(value: &str) -> Option<Timing> {
        let mut parts = value.split_whitespace();
        let time = parts.next()?;
        let (number, divisor) = if let Some(ms) = time.strip_suffix("ms") {
            (ms, 1000.)
        } else {
            (time.strip_suffix('s')?, 1.)
        };
        let duration = Duration::try_from_secs_f64(number.parse::<f64>().ok()? / divisor).ok()?;
        let linear = match parts.next() {
            None | Some("ease") => false,
            Some("linear") => true,
            _ => return None,
        };
        parts
            .next()
            .is_none()
            .then_some(Timing { duration, linear })
    }

    fn timing(transition: Option<Self>, property: Property) -> Timing {
        transition
            .filter(|t| t.property.is_none_or(|p| p == property))
            .map_or_else(Timing::default, |t| t.timing)
    }
}

fn curve(timing: Timing) -> Curve {
    if timing.duration.is_zero() {
        return Curve::Instant;
    }
    Curve::tween(
        timing.duration.as_secs_f32(),
        if timing.linear {
            Easing::LINEAR
        } else {
            Easing::EASE
        },
    )
}

/// Paint `path` with its `:hover` and `:active` background and border, moving between them as the
/// style sheet's transitions say. Rune tracks the pointer without rebuilding the view.
// shortcut: hover only changes fill and border, extend when a sheet's hover shadow or text matters.
pub(in crate::rune_shell) fn hover(path: &str, element: El) -> El {
    let normal = paint(path);
    let over = paint(&format!("{path}:hover"));
    let down = paint(&format!("{path}:hover:active"));
    let mut element = normal.apply(element);
    // Rune mixes replaced fills in linear light. An opaque wash fades to the same color in sRGB, as CSS does.
    let wash = [over.background, down.background]
        .iter()
        .flatten()
        .all(|color| color.a == 1.);
    if over.background != normal.background
        && let Some(color) = over.background
    {
        element = if wash {
            element.hover(color.into())
        } else {
            element.hover_fill(color.into())
        };
    }
    if over.border_color != normal.border_color
        && let Some(color) = over.border_color
    {
        element = element.hover_border(color.into());
    }
    if down.background != over.background
        && let Some(color) = down.background
    {
        element = if wash {
            element.press(color.into())
        } else {
            element.press_fill(color.into())
        };
    }
    let timing = |transition| curve(Transition::timing(transition, Property::Background));
    element.hover_motion(timing(over.transition), timing(normal.transition))
}

/// The border color of an element that changes style, such as a pill that opens. Its view steps it
/// in `poll`, as Rune would animate the element's frame along with it.
#[derive(Default)]
pub(in crate::rune_shell) struct BorderFade(Option<Tween>);

struct Tween {
    from: Rgba,
    to: Rgba,
    since: Instant,
    timing: Timing,
}

impl BorderFade {
    /// Head for the border color of `path`, or `fallback`. Returns whether it is still moving.
    pub fn step(&mut self, path: &str, fallback: Rgba) -> bool {
        let paint = paint(path);
        let timing = if ui::reduce_motion() {
            Timing::default()
        } else {
            Transition::timing(paint.transition, Property::Border)
        };
        let now = Instant::now();
        self.retarget(now, paint.border_color.unwrap_or(fallback), timing);
        self.0.as_ref().is_some_and(|tween| tween.sample(now).1)
    }

    pub fn color(&self) -> Option<Rgba> {
        self.0.as_ref().map(|tween| tween.sample(Instant::now()).0)
    }

    fn retarget(&mut self, now: Instant, to: Rgba, timing: Timing) {
        if timing.duration.is_zero() || self.0.as_ref().is_none_or(|tween| tween.to != to) {
            let from = self.0.as_ref().map_or(to, |tween| tween.sample(now).0);
            self.0 = Some(Tween {
                from,
                to,
                since: now,
                timing,
            });
        }
    }
}

impl Tween {
    fn sample(&self, now: Instant) -> (Rgba, bool) {
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed >= self.timing.duration || self.from == self.to {
            return (self.to, false);
        }
        let t = elapsed.as_secs_f64() / self.timing.duration.as_secs_f64();
        let t = if self.timing.linear {
            t
        } else {
            crate::motion::Easing::CssEase.sample(t)
        };
        (self.from.mix(self.to, t as f32), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_pill_list_uses_one_css_timing() {
        let list = "background-color 150ms ease, border-color 150ms ease, box-shadow 150ms ease";
        let transition = Transition::parse(list).unwrap();
        assert_eq!(transition.timing.duration, Duration::from_millis(150));
        assert!(!transition.timing.linear);
        assert!(Transition::parse(&list.replace("box-shadow 150ms", "box-shadow 100ms")).is_none());
        let now = Instant::now();
        let at = |fade: &BorderFade, now| fade.0.as_ref().unwrap().sample(now);
        let mut fade = BorderFade::default();
        let (closed, open) = (super::super::rgb(0xdc3828), super::super::rgb(0x2848dc));
        fade.retarget(now, closed, Timing::default());
        fade.retarget(now, open, transition.timing);
        let reverse = now + Duration::from_millis(40);
        let visible = at(&fade, reverse);
        assert!(visible.1 && visible.0 != closed && visible.0 != open);
        fade.retarget(reverse, closed, transition.timing);
        assert_eq!(at(&fade, reverse).0, visible.0);
        fade.retarget(reverse, open, Timing::default());
        assert_eq!(at(&fade, reverse), (open, false));
    }

    #[test]
    fn shipped_circle_border_timing_survives_the_expanded_rule_and_honors_none() {
        let engine = crate::theme::generate(&crate::config::ThemeConfig::default()).unwrap();
        let path = "box.island-surface.circle-surface.circle-expanded";
        let matched = |css| {
            let user = super::super::Sheet::parse(css, true);
            let (_, rules) = super::super::compile(&engine, &user, &Default::default());
            Transition::timing(rules.lookup(path).transition, Property::Border)
        };
        assert_eq!(matched("").duration, Duration::from_millis(150));
        assert!(!matched("").linear);
        assert_eq!(
            matched(".circle-surface { transition: border-color 650ms linear; }").duration,
            Duration::from_millis(650)
        );
        assert_eq!(
            matched(".circle-surface { transition: none; }").duration,
            Duration::ZERO
        );
    }

    #[test]
    fn a_transition_only_times_its_own_property() {
        assert!(Transition::parse("opacity 200ms linear").is_none());
        assert!(Transition::parse("all -200ms linear").is_none());
        for css in ["none", "border-color 1s", "background-color 1s"] {
            let transition = Transition::parse(css);
            assert!(transition.is_some());
            assert_eq!(
                Transition::timing(transition, Property::Border)
                    .duration
                    .is_zero(),
                css != "border-color 1s"
            );
        }
    }
}
