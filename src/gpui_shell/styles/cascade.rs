use super::hover::Transition;
use super::{Sheet, color, finite, font_stack};
use gpui::{
    BackgroundGradient, BoxShadow, FontWeight, GradientDirection, GradientPosition, GradientStop,
    LinearBackground, Pixels, Refineable, StyleRefinement, Styled, px,
};
use std::{collections::HashMap, rc::Rc, sync::Arc};

#[derive(Clone, Default, PartialEq)]
pub(super) struct Paint {
    pub style: StyleRefinement,
    pub icon_size: Option<Pixels>,
    pub glyph_size: Option<Pixels>,
    pub transition: Option<Transition>,
}

impl Paint {
    fn refine(&mut self, next: &Self) {
        self.style.refine(&next.style);
        self.icon_size = next.icon_size.or(self.icon_size);
        self.glyph_size = next.glyph_size.or(self.glyph_size);
        self.transition = next.transition.or(self.transition);
    }
}

fn pixels(text: &str) -> Option<Pixels> {
    let n = if text == "0" {
        0.
    } else {
        finite(text.strip_suffix("px")?)?
    };
    (n >= 0.).then(|| px(n))
}

fn split_value(value: &str, separator: impl Fn(char) -> bool) -> impl Iterator<Item = &str> {
    let mut depth: usize = 0;
    value.split(move |c| match c {
        '(' => {
            depth += 1;
            false
        }
        ')' => {
            depth = depth.saturating_sub(1);
            false
        }
        _ => depth == 0 && separator(c),
    })
}

fn direction(text: &str) -> Option<GradientDirection> {
    use GradientDirection::{Corner, Degrees};
    let words = text.split_whitespace().collect::<Vec<_>>();
    Some(match words.as_slice() {
        ["to", "top"] => Degrees(0.),
        ["to", "right"] => Degrees(90.),
        ["to", "bottom"] => Degrees(180.),
        ["to", "left"] => Degrees(270.),
        ["to", "right", "top"] | ["to", "top", "right"] => Corner(1, -1),
        ["to", "right", "bottom"] | ["to", "bottom", "right"] => Corner(1, 1),
        ["to", "left", "top"] | ["to", "top", "left"] => Corner(-1, -1),
        ["to", "left", "bottom"] | ["to", "bottom", "left"] => Corner(-1, 1),
        [angle] => {
            let degrees = [
                ("deg", 1.),
                ("grad", 0.9),
                ("rad", 180. / std::f32::consts::PI),
                ("turn", 360.),
            ]
            .into_iter()
            .find_map(|(unit, factor)| Some(finite(angle.strip_suffix(unit)?)? * factor))?;
            Degrees(degrees.is_finite().then_some(degrees.rem_euclid(360.))?)
        }
        _ => return None,
    })
}

fn stop_position(value: &str) -> Option<GradientPosition> {
    if let Some(percent) = value.strip_suffix('%') {
        return Some(GradientPosition::Fraction(finite(percent)? / 100.));
    }
    let pixels = finite(value.strip_suffix("px").unwrap_or(value))?;
    (value.ends_with("px") || pixels == 0.).then_some(GradientPosition::Pixels(pixels))
}

fn gradient(value: &str, names: &HashMap<String, String>) -> Option<BackgroundGradient> {
    let args = value.strip_prefix("linear-gradient(")?.strip_suffix(')')?;
    let mut parts = split_value(args, |c| c == ',').map(str::trim).peekable();
    let direction = if let Some(direction) = direction(parts.peek()?) {
        parts.next();
        direction
    } else {
        GradientDirection::Degrees(180.)
    };
    let mut stops = Vec::new();
    let mut color_count = 0;
    for part in parts {
        let mut tokens = split_value(part, char::is_whitespace).filter(|s| !s.is_empty());
        let mut color = color(tokens.next()?, names, 0)?;
        color.a = color.a.clamp(0., 1.);
        let position = match tokens.next() {
            Some(value) => Some(stop_position(value)?),
            None => None,
        };
        stops.push(GradientStop { color, position });
        if let Some(value) = tokens.next() {
            stops.push(GradientStop {
                color,
                position: Some(stop_position(value)?),
            });
        }
        if tokens.next().is_some() || stops.len() > 64 {
            return None;
        }
        color_count += 1;
    }
    (color_count >= 2)
        .then(|| BackgroundGradient::Linear(Arc::new(LinearBackground { direction, stops })))
}

fn box_shadow(value: &str, names: &HashMap<String, String>) -> Option<BoxShadow> {
    let mut lengths = Vec::new();
    let mut shade = None;
    let mut inset = false;
    for token in split_value(value, char::is_whitespace).filter(|s| !s.is_empty()) {
        if token == "inset" && !inset {
            inset = true;
        } else if let Some(length) = token
            .strip_suffix("px")
            .and_then(finite)
            .or_else(|| matches!(token, "0" | "-0" | "+0").then_some(0.))
        {
            if lengths.len() == 4 || length.abs() > 4096. {
                return None;
            }
            lengths.push(length);
        } else if shade.is_some() {
            return None;
        } else {
            shade = Some(color(token, names, 0)?);
        }
    }
    let &[x, y, ..] = lengths.as_slice() else {
        return None;
    };
    let blur = lengths.get(2).copied().unwrap_or(0.);
    if blur < 0. {
        return None;
    }
    let shadow = BoxShadow::new(px(x), px(y), shade?.into())
        .blur_radius(px(blur))
        .spread_radius(px(lengths.get(3).copied().unwrap_or(0.)));
    Some(if inset { shadow.inset() } else { shadow })
}

/// `"tnum", "liga" 0, "ss01" on`; `normal` clears. Invalid lists are ignored.
fn font_features(value: &str) -> Option<gpui::FontFeatures> {
    if value == "normal" {
        return Some(gpui::FontFeatures::default());
    }
    let mut list = Vec::new();
    for item in split_value(value, |c| c == ',') {
        let mut parts = item.split_whitespace();
        let tag = parts.next()?.trim_matches(['"', '\'']);
        let on = match parts.next() {
            None | Some("on") => 1,
            Some("off") => 0,
            Some(n) => n.parse().ok()?,
        };
        if parts.next().is_some() || tag.len() != 4 || !tag.is_ascii() {
            return None;
        }
        list.push((tag.to_owned(), on));
    }
    Some(gpui::FontFeatures(std::sync::Arc::new(list)))
}

fn declarations(
    props: &[(String, String)],
    names: &HashMap<String, String>,
    fonts: &HashMap<String, String>,
    user: bool,
) -> Paint {
    let mut paint = Paint::default();
    let mut s = StyleRefinement::default();
    for (key, value) in props {
        let v = value.as_str();
        match key.as_str() {
            "color" => {
                if let Some(c) = color(v, names, 0) {
                    s = s.text_color(c);
                }
            }
            "background" | "background-color" => {
                if let Some(c) = color(v, names, 0) {
                    s = s.bg(c);
                    if key == "background" {
                        s.background_gradient = Some(BackgroundGradient::None);
                    }
                } else if user
                    && key == "background"
                    && let Some(fill) = gradient(v, names)
                {
                    s = s.bg(gpui::transparent_black());
                    s.background_gradient = Some(fill);
                }
            }
            "background-image" if user => {
                if v == "none" {
                    s.background_gradient = Some(BackgroundGradient::None);
                } else if let Some(fill) = gradient(v, names) {
                    s.background_gradient = Some(fill);
                }
            }
            "box-shadow" => {
                if v == "none" {
                    s = s.shadow(Vec::new());
                } else if let Some(mut shadows) = split_value(v, |c| c == ',')
                    .take(17)
                    .map(|value| box_shadow(value, names))
                    .collect::<Option<Vec<_>>>()
                    .filter(|shadows| shadows.len() <= 16)
                {
                    // CSS lists the topmost shadow first; GPUI paints in vector order.
                    shadows.reverse();
                    s = s.shadow(shadows);
                }
            }
            "border-color" => {
                if let Some(c) = color(v, names, 0) {
                    s = s.border_color(c);
                }
            }
            "border" => {
                if v == "none" || v == "0" {
                    if user {
                        s = s.border_0();
                    }
                } else if let Some((width, rest)) = v.split_once(char::is_whitespace)
                    && let Some(width) = pixels(width)
                    && let Some(rest) = rest.trim().strip_prefix("solid")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    if user {
                        s = s.border(width);
                    }
                    if let Some(c) = color(rest.trim(), names, 0) {
                        s = s.border_color(c);
                    }
                }
            }
            "opacity" => {
                if let Some(v) = finite(v) {
                    s = s.opacity(v.clamp(0., 1.));
                }
            }
            "transition" => paint.transition = Transition::parse(v).or(paint.transition),
            "font-family" => font_stack(&mut s, v, fonts),
            "font-weight" => {
                let weight = match v {
                    "bold" => Some(700.),
                    "normal" => Some(400.),
                    _ => finite(v),
                };
                if let Some(weight) = weight.filter(|w| (1. ..=1000.).contains(w)) {
                    s = s.font_weight(FontWeight(weight));
                }
            }
            "font-feature-settings" => {
                if let Some(f) = font_features(v) {
                    s.text.font_features = Some(f);
                }
            }
            "font-style" if v == "italic" => s = s.italic(),
            "font-style" if v == "normal" => s = s.not_italic(),
            "font-size" => {
                if let Some(n) = pixels(v) {
                    paint.glyph_size = Some(n);
                    if user {
                        s = s.text_size(n);
                    }
                }
            }
            "-gtk-icon-size" => {
                if let Some(n) = pixels(v) {
                    paint.icon_size = Some(n);
                }
            }
            // Native views own built-in geometry, including per-output scaling.
            "border-radius" if user => {
                if let Some(n) = pixels(v) {
                    s = s.rounded(n);
                }
            }
            "border-width" if user => {
                if let Some(n) = pixels(v) {
                    s = s.border(n);
                }
            }
            "min-width" if user => {
                if let Some(n) = pixels(v) {
                    s = s.min_w(n);
                }
            }
            "min-height" if user => {
                if let Some(n) = pixels(v) {
                    s = s.min_h(n);
                }
            }
            "padding" if user => {
                let Some(ns) = v.split_whitespace().map(pixels).collect::<Option<Vec<_>>>() else {
                    continue;
                };
                s = match ns.as_slice() {
                    [a] => s.p(*a),
                    [y, x] => s.py(*y).px(*x),
                    [t, x, b] => s.pt(*t).px(*x).pb(*b),
                    [t, r, b, l] => s.pt(*t).pr(*r).pb(*b).pl(*l),
                    _ => s,
                };
            }
            _ => {}
        }
    }
    paint.style = s;
    paint
}

#[derive(Default)]
pub(super) struct Rules {
    rules: Vec<(Selector, Rc<Paint>)>,
    base_count: usize,
}

impl Rules {
    pub fn add(
        &mut self,
        sheet: &Sheet,
        names: &HashMap<String, String>,
        fonts: &HashMap<String, String>,
        user: bool,
    ) {
        let start = self.rules.len();
        for (list, props) in &sheet.rules {
            let paint = declarations(props, names, fonts, user);
            if paint == Paint::default() {
                continue;
            }
            let paint = Rc::new(paint);
            for selector in list.iter().filter_map(|s| Selector::parse(s)) {
                self.rules.push((selector, Rc::clone(&paint)));
            }
        }
        // Stable sort: later declarations win at equal specificity, and the
        // entire user provider remains higher priority than built-in rules.
        self.rules[start..].sort_by_key(|(s, _)| s.specificity);
        if !user {
            self.base_count = self.rules.len();
        }
    }

    pub fn lookup(&self, path: &str) -> Paint {
        // Protected lock elements keep their existing native default paint.
        let protected = path
            .split_whitespace()
            .next()
            .is_some_and(|root| atoms(root).any(|atom| atom == ".mithshell-lock"));
        let path: Vec<_> = path.split_whitespace().collect();
        let mut paint = Paint::default();
        let apply = |rules: &[(Selector, Rc<Paint>)], paint: &mut Paint| {
            for (selector, rule) in rules {
                if matches_path(&selector.parts, &path) {
                    paint.refine(rule);
                }
            }
        };
        let (base, user) = self.rules.split_at(self.base_count);
        apply(base, &mut paint);
        if protected {
            paint.style.box_shadow = None;
        }
        apply(user, &mut paint);
        paint
    }
}

struct Selector {
    parts: Vec<(String, Combinator)>,
    specificity: (usize, usize, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Sibling,
}

// Each atom retains its prefix: `button`, `#dismiss`, `.active`, `:selected`.
fn atoms(node: &str) -> impl Iterator<Item = &str> {
    let mut start = 0;
    node.match_indices(['#', '.', ':'])
        .map(|(i, _)| i)
        .filter(|&i| i != 0)
        .chain(std::iter::once(node.len()))
        .map(move |end| {
            let atom = &node[start..end];
            start = end;
            atom
        })
}

impl Selector {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = Vec::new();
        let mut specificity = (0, 0, 0);
        use Combinator::*;
        let mut relation = Descendant;
        for part in text
            .replace('>', " > ")
            .replace('+', " + ")
            .replace('~', " ~ ")
            .split_whitespace()
        {
            if let Some(combinator) = match part {
                ">" => Some(Child),
                "+" => Some(Adjacent),
                "~" => Some(Sibling),
                _ => None,
            } {
                if parts.is_empty() || relation != Descendant {
                    return None;
                }
                relation = combinator;
                continue;
            }
            for atom in atoms(part) {
                let name = atom.trim_start_matches(['.', '#', ':']);
                if atom == "*" {
                    continue;
                }
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                {
                    return None;
                }
                match atom.as_bytes()[0] {
                    b'#' => specificity.0 += 1,
                    b'.' | b':' => specificity.1 += 1,
                    _ => specificity.2 += 1,
                }
            }
            parts.push((part.into(), relation));
            relation = Descendant;
        }
        (!parts.is_empty() && relation == Descendant).then_some(Self { parts, specificity })
    }
}

fn matches_path(parts: &[(String, Combinator)], path: &[&str]) -> bool {
    let Some((siblings, ancestors)) = path.split_last() else {
        return false;
    };
    matches_node(parts, siblings, ancestors)
}

// Each path level lists preceding siblings with `+`, oldest first. Its
// rightmost node is the one being painted (or the direct ancestor).
fn matches_node(parts: &[(String, Combinator)], siblings: &str, ancestors: &[&str]) -> bool {
    let Some(((last, relation), rest)) = parts.split_last() else {
        return false;
    };
    let (previous, node) = siblings.rsplit_once('+').unwrap_or(("", siblings));
    if !atoms(last).all(|wanted| wanted == "*" || atoms(node).any(|atom| atom == wanted)) {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    match *relation {
        Combinator::Child => matches_path(rest, ancestors),
        Combinator::Adjacent => !previous.is_empty() && matches_node(rest, previous, ancestors),
        Combinator::Sibling => {
            let mut candidates = previous;
            while !candidates.is_empty() {
                if matches_node(rest, candidates, ancestors) {
                    return true;
                }
                candidates = candidates.rsplit_once('+').map_or("", |(before, _)| before);
            }
            false
        }
        Combinator::Descendant => (1..=ancestors.len())
            .rev()
            .any(|end| matches_path(rest, &ancestors[..end])),
    }
}

#[cfg(test)]
mod sibling_tests {
    use super::*;

    #[test]
    fn sibling_combinators_use_preceding_nodes_at_the_same_depth() {
        let path = ["box.content", "box.first+box.slot+label.battery"];
        let matches = |text| matches_path(&Selector::parse(text).unwrap().parts, &path);
        assert!(matches(".content > .slot + label"));
        assert!(matches(".content > .first ~ label"));
        assert!(matches(".content > .first ~ .slot + label"));
        assert!(!matches(".first + label"));
        assert!(!matches(".content > .first label"));
        assert!(!matches(".content + label"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_feature_settings_parse_tags_with_state() {
        let f = |v| font_features(v).map(|f| f.0.to_vec());
        assert_eq!(f("\"tnum\""), Some(vec![("tnum".into(), 1)]));
        assert_eq!(
            f("\"tnum\", 'liga' off, \"ss01\" 2"),
            Some(vec![
                ("tnum".into(), 1),
                ("liga".into(), 0),
                ("ss01".into(), 2)
            ])
        );
        assert_eq!(f("normal"), Some(vec![]));
        assert_eq!(f("tn"), None);
        assert_eq!(f("\"tnum\" x"), None);
    }

    #[test]
    fn shipped_shadows_cascade_by_state_with_an_explicit_user_reset() {
        let names = HashMap::new();
        let base = Sheet::parse(
            ".island-surface, .compact-pill { box-shadow: 0 3px 10px black, inset 0 1px white; }
             .island-expanded .compact-pill { box-shadow: inset 0 1px white; }",
            true,
        );
        let mut rules = Rules::default();
        rules.add(&base, &names, &names, false);
        let compact = "box.island-surface button.compact-pill";
        let expanded = "box.island-surface.island-expanded button.compact-pill";
        let lock = "window.mithshell-lock.scale-medium contents box.island-surface.lock-card";
        assert!(
            rules
                .lookup(compact)
                .style
                .box_shadow
                .unwrap()
                .iter()
                .any(|s| !s.inset)
        );
        assert!(
            rules
                .lookup(expanded)
                .style
                .box_shadow
                .unwrap()
                .iter()
                .all(|s| s.inset)
        );
        assert!(rules.lookup(lock).style.box_shadow.is_none());

        let user = Sheet::parse(
            ".compact-pill { box-shadow: none; } .lock-card { box-shadow: 1px 0 red; }",
            true,
        );
        rules.add(&user, &names, &names, true);
        assert!(rules.lookup(expanded).style.box_shadow.unwrap().is_empty());
        assert_eq!(rules.lookup(lock).style.box_shadow.unwrap().len(), 1);
    }

    #[test]
    fn parses_general_gradient_stops_without_normalizing_them_before_layout() {
        let Some(BackgroundGradient::Linear(value)) = gradient(
            "linear-gradient(to top left, red -10px, rgba(40, 80, 120, .5), blue 60% 80%, white 120%)",
            &HashMap::new(),
        ) else {
            panic!("missing gradient");
        };
        assert_eq!(value.direction, GradientDirection::Corner(-1, -1));
        assert_eq!(
            value
                .stops
                .iter()
                .map(|stop| stop.position)
                .collect::<Vec<_>>(),
            [
                Some(GradientPosition::Pixels(-10.)),
                None,
                Some(GradientPosition::Fraction(0.6)),
                Some(GradientPosition::Fraction(0.8)),
                Some(GradientPosition::Fraction(1.2)),
            ]
        );
        assert!((value.stops[1].color.a - 0.5).abs() < 0.004);
        assert_eq!(value.stops[2].color, value.stops[3].color);
        assert!(gradient("linear-gradient(red, url(image))", &HashMap::new()).is_none());
    }

    #[test]
    fn background_layers_and_shadows_follow_source_order() {
        let sheet = Sheet::parse(
            r#"
            button {
                background-image: linear-gradient(to right, rgb(255, 0, 0) 20%, blue 80%);
                background-color: yellow;
                box-shadow: inset 1px -2px alpha(black, 0.5), 5px 0 0 1px green;
                box-shadow: 0 0 -2px red;
            }
            button.clear { background-image: none; box-shadow: none; }
            button.reset { background: #123456; }
            "#,
            true,
        );
        let mut rules = Rules::default();
        rules.add(&sheet, &HashMap::new(), &HashMap::new(), true);
        let button = rules.lookup("button").style;
        let Some(BackgroundGradient::Linear(gradient)) = button.background_gradient else {
            panic!("missing linear gradient");
        };
        assert_eq!(gradient.direction, GradientDirection::Degrees(90.));
        assert_eq!(
            gradient.stops[0].position,
            Some(GradientPosition::Fraction(0.2))
        );
        assert_eq!(
            gradient.stops[1].position,
            Some(GradientPosition::Fraction(0.8))
        );
        let shadows = button.box_shadow.unwrap();
        assert_eq!(shadows.len(), 2);
        assert_eq!(shadows[0].spread_radius, px(1.));
        assert!(shadows[1].inset);
        assert_eq!(shadows[1].offset.y, px(-2.));
        let cleared = rules.lookup("button.clear").style;
        assert_eq!(cleared.background_gradient, Some(BackgroundGradient::None));
        assert_eq!(
            cleared.background.unwrap().color().unwrap().as_solid(),
            Some(gpui::rgb(0xffff00).into())
        );
        assert!(cleared.box_shadow.unwrap().is_empty());
        let reset = rules.lookup("button.reset").style;
        assert_eq!(
            reset.background.unwrap().color().unwrap().as_solid(),
            Some(gpui::rgb(0x123456).into())
        );
    }
}
