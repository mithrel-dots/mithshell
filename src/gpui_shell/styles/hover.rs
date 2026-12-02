use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    App, Div, Element, Fill, IntoElement, Refineable, RenderOnce, Rgba, Stateful, Window,
    prelude::*,
};

use crate::motion::Easing;

use super::{Paint, apply, paint};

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

/// Apply native hover declarations, animating a solid background when requested.
/// The element must have a stable ID; hover state is scoped to that element.
pub(in crate::gpui_shell) fn paint_hover(
    cx: &App,
    path: &str,
    button: Stateful<Div>,
    animate: bool,
) -> impl IntoElement {
    HoverPaint {
        button: apply(cx, path, button),
        hovered: paint(cx, &format!("{path}:hover")),
        normal: Transition::timing(paint(cx, path).transition, Property::Background),
        animate,
    }
}

#[derive(IntoElement)]
struct HoverPaint {
    button: Stateful<Div>,
    hovered: Rc<Paint>,
    normal: Timing,
    animate: bool,
}

fn solid(background: Option<&Fill>) -> Option<Rgba> {
    match background {
        None => Some(gpui::transparent_black().into()),
        Some(fill) => fill.color()?.as_solid().map(Into::into),
    }
}

impl RenderOnce for HoverPaint {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut button = self.button;
        let mut hover = self.hovered.style.clone();
        let enter = Transition::timing(self.hovered.transition, Property::Background);
        let base = button.style().background.as_ref();
        let motion = [self.normal, enter];
        if self.animate
            && motion
                .iter()
                .any(|transition| !transition.duration.is_zero())
            && let Some(rest) = solid(base)
            && let Some(over) = solid(hover.background.as_ref().or(base))
            && rest != over
        {
            let colors = [rest, over];
            let id = Element::id(&button).expect("CSS hover control needs a stable ID");
            let state = window.with_id(id, |window| {
                window.use_keyed_state("css-hover", cx, |_, _| (false, ColorTransition::default()))
            });
            let (background, animating) = state.update(cx, |(target, state), _| {
                let index = usize::from(*target);
                let now = Instant::now();
                state.retarget(now, colors[index], motion[index]);
                state.sample(now, colors[index])
            });
            if animating {
                window.request_animation_frame();
            }
            hover.background = None;
            button = button.bg(background).on_hover(move |&target, _, cx| {
                state.update(cx, |(hovered, _), cx| {
                    *hovered = target;
                    cx.notify();
                });
            });
        }
        button.hover(|mut style| {
            style.refine(&hover);
            style
        })
    }
}

#[derive(Default)]
pub(crate) struct ColorTransition(Option<Tween>);

struct Tween {
    to: Rgba,
    from: Rgba,
    since: Instant,
    timing: Timing,
}

impl ColorTransition {
    fn retarget(&mut self, now: Instant, to: Rgba, timing: Timing) {
        if timing.duration.is_zero() || self.0.as_ref().is_none_or(|t| t.to != to) {
            let (from, _) = self.sample(now, to);
            self.0 = Some(Tween {
                to,
                from,
                since: now,
                timing,
            });
        }
    }

    fn sample(&self, now: Instant, fallback: Rgba) -> (Rgba, bool) {
        self.0.as_ref().map_or((fallback, false), |t| t.sample(now))
    }
}

impl Tween {
    fn sample(&self, now: Instant) -> (Rgba, bool) {
        let to = self.to;
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed >= self.timing.duration || self.from == to {
            return (to, false);
        }
        let t = elapsed.as_secs_f64() / self.timing.duration.as_secs_f64();
        let t = if self.timing.linear {
            t
        } else {
            Easing::CssEase.sample(t)
        } as f32;
        let from_weight = self.from.a * (1. - t);
        let to_weight = to.a * t;
        let a = from_weight + to_weight;
        if a == 0. {
            return (gpui::transparent_black().into(), true);
        }
        let mix = |from, to| (from * from_weight + to * to_weight) / a;
        (
            Rgba {
                r: mix(self.from.r, to.r),
                g: mix(self.from.g, to.g),
                b: mix(self.from.b, to.b),
                a,
            },
            true,
        )
    }
}

pub(crate) fn paint_border<T: Styled>(
    cx: &App,
    window: &Window,
    path: &str,
    mut element: T,
    state: &mut ColorTransition,
) -> T {
    let matched = paint(cx, path);
    element.style().refine(&matched.style);
    let Some(target) = element.style().border_color.map(Rgba::from) else {
        return element;
    };
    let timing = border_timing(matched.transition, cx.reduce_motion());
    let now = Instant::now();
    state.retarget(now, target, timing);
    let (color, moving) = state.sample(now, target);
    if moving {
        window.request_animation_frame();
    }
    element.border_color(color)
}

fn border_timing(transition: Option<Transition>, reduce_motion: bool) -> Timing {
    if reduce_motion {
        Timing::default()
    } else {
        // Like GTK, --no-animations controls shell geometry, not CSS motion.
        Transition::timing(transition, Property::Border)
    }
}

pub(in crate::gpui_shell) fn paint_pill_border(
    cx: &App,
    window: &Window,
    path: &str,
    element: Div,
    state: &mut ColorTransition,
    show_outset_shadow: bool,
) -> Div {
    let normal = paint(cx, path);
    let mut hovered = paint(cx, &format!("{path}:hover")).style.clone();
    hovered.corner_radii = Default::default();
    // A full hover lookup includes the ordinary border. Only an actual
    // hover override should supersede the currently interpolated border.
    if hovered.border_color == normal.style.border_color {
        hovered.border_color = None;
    }
    let mut element = paint_border(cx, window, path, element, state);
    if !show_outset_shadow {
        for shadows in [&mut element.style().box_shadow, &mut hovered.box_shadow]
            .into_iter()
            .flatten()
        {
            shadows.retain(|shadow| shadow.inset);
        }
    }
    element.hover(|mut style| {
        style.refine(&hovered);
        style
    })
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
        assert_eq!(border_timing(Some(transition), false), transition.timing);
        assert_eq!(border_timing(Some(transition), true), Timing::default());
        assert!(Transition::parse(&list.replace("box-shadow 150ms", "box-shadow 100ms")).is_none());
        let now = Instant::now();
        let mut state = ColorTransition::default();
        let (closed, open) = (gpui::rgb(0xdc3828), gpui::rgb(0x2848dc));
        state.retarget(now, closed, Timing::default());
        state.retarget(now, open, transition.timing);
        let reverse = now + Duration::from_millis(40);
        let visible = state.sample(reverse, open);
        state.retarget(reverse, closed, transition.timing);
        assert_eq!(state.sample(reverse, closed), visible);
        state.retarget(reverse, open, border_timing(Some(transition), true));
        assert_eq!(state.sample(reverse, open), (open, false));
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
    fn linear_solid_hover_has_intermediate_and_exact_endpoints() {
        let since = Instant::now();
        let colors = [gpui::rgb(0xff0000), gpui::rgb(0x0000ff)];
        let mut tween = ColorTransition::default();
        let timing = Transition::timing(
            Transition::parse("background-color 200ms linear"),
            Property::Background,
        );
        tween.retarget(since, colors[0], Timing::default());
        tween.retarget(since, colors[1], timing);
        let halfway = since + Duration::from_millis(100);
        let (half, active) = tween.sample(halfway, colors[0]);
        assert!(active);
        assert_eq!((half.r, half.b, half.a), (0.5, 0.5, 1.));
        assert_eq!(
            tween.sample(since + Duration::from_millis(200), colors[0]),
            (colors[1], false)
        );
        assert!(Transition::parse("opacity 200ms linear").is_none());
        assert!(Transition::parse("all -200ms linear").is_none());
        tween.retarget(halfway, colors[0], timing);
        assert_eq!(tween.sample(halfway, colors[0]), (half, true));
        assert_eq!(
            tween.sample(halfway + Duration::from_millis(200), colors[1]),
            (colors[0], false)
        );
        tween.retarget(halfway, colors[1], Timing::default());
        assert_eq!(tween.sample(halfway, colors[0]), (colors[1], false));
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
