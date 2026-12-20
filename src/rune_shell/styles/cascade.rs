use super::{Fonts, Rgba, Sheet, color, color::finite, hover::Transition, intern};
use rune::{Color, El, Shadow, Shape, shape::Gradient};
use std::{collections::HashMap, rc::Rc};

/// Every declaration that reaches a paint, `None` where no rule set it.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Paint {
    // Inherited by text.
    pub color: Option<Rgba>,
    pub family: Option<&'static str>,
    pub weight: Option<f32>,
    pub italic: Option<bool>,
    pub features: Option<&'static str>,
    /// Only from the user's sheet. Native views own built-in text sizes and geometry.
    pub text_size: Option<f32>,
    // Boxes.
    pub background: Option<Rgba>,
    pub gradient: Option<Option<Rc<LinearGradient>>>,
    pub shadows: Option<Rc<[BoxShadow]>>,
    pub border_color: Option<Rgba>,
    pub border_width: Option<f32>,
    pub opacity: Option<f32>,
    pub radius: Option<f32>,
    pub min_width: Option<f32>,
    pub min_height: Option<f32>,
    /// Top, right, bottom, left.
    pub padding: Option<[f32; 4]>,
    // Icons.
    pub icon_size: Option<f32>,
    pub glyph_size: Option<f32>,
    pub transition: Option<Transition>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BoxShadow {
    pub offset: [f32; 2],
    pub blur: f32,
    pub spread: f32,
    pub color: Rgba,
    pub inset: bool,
}

macro_rules! refine {
    ($self:ident, $next:ident, $($field:ident),*) => {
        $(if $next.$field.is_some() {
            $self.$field = $next.$field.clone();
        })*
    };
}

impl Paint {
    fn refine(&mut self, next: &Self) {
        self.inherit(next);
        refine!(
            self,
            next,
            background,
            gradient,
            shadows,
            border_color,
            border_width,
            opacity,
            radius,
            min_width,
            min_height,
            padding,
            icon_size,
            glyph_size,
            transition
        );
    }

    /// Take over what CSS passes from an element to its children.
    pub fn inherit(&mut self, next: &Self) {
        refine!(
            self, next, color, family, weight, italic, features, text_size
        );
    }

    pub fn apply(&self, mut element: El) -> El {
        if let Some(color) = self.background {
            element = element.fill(color.into());
        }
        if self.border_color.is_some() || self.border_width.is_some() {
            let width = self.border_width.unwrap_or(element.vis.border_width());
            let color = self.border_color.map_or(element.vis.border(), Into::into);
            // CSS borders take up space.
            element = element.border(width, color).border_layout();
        }
        if let Some(radius) = self.radius {
            element = element.radius(radius);
        }
        if let Some(opacity) = self.opacity {
            element = element.opacity(opacity);
        }
        if let Some(width) = self.min_width {
            element = element.min_w(width);
        }
        if let Some(height) = self.min_height {
            element = element.min_h(height);
        }
        if let Some([top, right, bottom, left]) = self.padding {
            element = element.pt(top).pr(right).pb(bottom).pl(left);
        }
        element = self.shadows(element);
        if let Some(Some(gradient)) = &self.gradient {
            if let Some((angle, stops)) = gradient.background() {
                return element.linear_gradient(angle, stops);
            }
            // shortcut: a shape also covers the border and inset shadows, draw them again on top
            // when a theme combines them with corner angles, pixel stops or over 16 stops.
            let gradient = gradient.clone();
            let radii = element.vis.radii();
            element = element.shape_with(move |size, _| {
                Shape::new().rounded_rect_corners_gradient(
                    [0., 0., size[0], size[1]],
                    radii,
                    gradient.layout(size),
                )
            });
        }
        element
    }

    /// Replaces the element's shadows with the declared ones, as a later rule does.
    pub fn shadows(&self, element: El) -> El {
        self.shadows_where(element, |_| true)
    }

    pub fn shadows_where(&self, mut element: El, keep: impl Fn(&BoxShadow) -> bool) -> El {
        if self.shadows.is_some() && element.vis.cold.get().is_some() {
            element.vis.cold_mut().shadows.clear();
        }
        for shadow in self
            .shadows
            .iter()
            .flat_map(|s| s.iter())
            .filter(|s| keep(s))
        {
            element = element.box_shadow(Shadow {
                x: shadow.offset[0],
                y: shadow.offset[1],
                blur: shadow.blur,
                spread: shadow.spread,
                color: shadow.color.into(),
                inset: shadow.inset,
            });
        }
        element
    }
}

fn pixels(text: &str) -> Option<f32> {
    let n = if text == "0" {
        0.
    } else {
        finite(text.strip_suffix("px")?)?
    };
    (n >= 0.).then_some(n)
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Direction {
    Degrees(f32),
    /// Toward a corner: the signs of x (right) and y (down).
    Corner(f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Position {
    Fraction(f32),
    Pixels(f32),
}

/// A CSS linear gradient. Corner angles and pixel stops depend on the painted box.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LinearGradient {
    direction: Direction,
    stops: Vec<(Rgba, Option<Position>)>,
}

impl LinearGradient {
    /// The angle and stops of a gradient that looks the same in a box of any size.
    fn background(&self) -> Option<(f32, Vec<(f32, Color)>)> {
        let Direction::Degrees(degrees) = self.direction else {
            return None;
        };
        let relative = self
            .stops
            .iter()
            .all(|(_, stop)| matches!(stop, None | Some(Position::Fraction(0.0..=1.0))));
        (relative && self.stops.len() <= 16).then(|| {
            let stops = self.layout([1., 1.]).stops().to_vec();
            (degrees.to_radians(), stops)
        })
    }

    fn layout(&self, [width, height]: [f32; 2]) -> Gradient {
        let [x, y] = match self.direction {
            Direction::Degrees(degrees) => {
                let (sin, cos) = degrees.to_radians().sin_cos();
                [sin, -cos]
            }
            // The 50% line passes through the two neighbouring corners.
            Direction::Corner(x, y) => {
                let length = width.hypot(height).max(f32::EPSILON);
                [x * height / length, y * width / length]
            }
        };
        let length = ((x * width).abs() + (y * height).abs()).max(f32::EPSILON);
        let mut positions: Vec<Option<f32>> = self
            .stops
            .iter()
            .map(|(_, position)| {
                position.map(|position| match position {
                    Position::Fraction(fraction) => fraction,
                    Position::Pixels(pixels) => pixels / length,
                })
            })
            .collect();
        if let [first, .., last] = positions.as_mut_slice() {
            first.get_or_insert(0.);
            last.get_or_insert(1.);
        }
        // Positions never go backwards; the ones left out spread evenly between their neighbours.
        let mut resolved: Vec<f32> = Vec::with_capacity(positions.len());
        let mut index = 0;
        while index < positions.len() {
            let floor = resolved.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            if let Some(position) = positions[index] {
                resolved.push(position.max(floor));
                index += 1;
                continue;
            }
            let next = index + positions[index..].iter().position(Option::is_some).unwrap();
            let end = positions[next].unwrap().max(floor);
            let gap = (next - index + 1) as f32;
            for step in 1..=next - index {
                resolved.push(floor + (end - floor) * step as f32 / gap);
            }
            index = next;
        }
        // Rune clamps stops to the line, so extend the line to the outermost ones.
        let start = resolved.first().copied().unwrap_or(0.).min(0.);
        let end = resolved.last().copied().unwrap_or(1.).max(1.);
        let point = |t: f32| {
            let along = (t - 0.5) * length;
            [width / 2. + x * along, height / 2. + y * along]
        };
        let stops: Vec<_> = self
            .stops
            .iter()
            .zip(resolved)
            .map(|((color, _), position)| ((position - start) / (end - start), (*color).into()))
            .collect();
        Gradient::linear(point(start), point(end), stops)
    }
}

fn direction(text: &str) -> Option<Direction> {
    use Direction::{Corner, Degrees};
    let words = text.split_whitespace().collect::<Vec<_>>();
    Some(match words.as_slice() {
        ["to", "top"] => Degrees(0.),
        ["to", "right"] => Degrees(90.),
        ["to", "bottom"] => Degrees(180.),
        ["to", "left"] => Degrees(270.),
        ["to", "right", "top"] | ["to", "top", "right"] => Corner(1., -1.),
        ["to", "right", "bottom"] | ["to", "bottom", "right"] => Corner(1., 1.),
        ["to", "left", "top"] | ["to", "top", "left"] => Corner(-1., -1.),
        ["to", "left", "bottom"] | ["to", "bottom", "left"] => Corner(-1., 1.),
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

fn stop_position(value: &str) -> Option<Position> {
    if let Some(percent) = value.strip_suffix('%') {
        return Some(Position::Fraction(finite(percent)? / 100.));
    }
    let pixels = finite(value.strip_suffix("px").unwrap_or(value))?;
    (value.ends_with("px") || pixels == 0.).then_some(Position::Pixels(pixels))
}

fn gradient(value: &str, names: &HashMap<String, String>) -> Option<Rc<LinearGradient>> {
    let args = value.strip_prefix("linear-gradient(")?.strip_suffix(')')?;
    let mut parts = split_value(args, |c| c == ',').map(str::trim).peekable();
    let direction = if let Some(direction) = direction(parts.peek()?) {
        parts.next();
        direction
    } else {
        Direction::Degrees(180.)
    };
    let mut stops = Vec::new();
    let mut color_count = 0;
    for part in parts {
        let mut tokens = split_value(part, char::is_whitespace).filter(|s| !s.is_empty());
        let mut color = color::parse(tokens.next()?, names)?;
        color.a = color.a.clamp(0., 1.);
        let position = match tokens.next() {
            Some(value) => Some(stop_position(value)?),
            None => None,
        };
        stops.push((color, position));
        if let Some(value) = tokens.next() {
            stops.push((color, Some(stop_position(value)?)));
        }
        if tokens.next().is_some() || stops.len() > 64 {
            return None;
        }
        color_count += 1;
    }
    (color_count >= 2).then(|| Rc::new(LinearGradient { direction, stops }))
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
            shade = Some(color::parse(token, names)?);
        }
    }
    let &[x, y, ..] = lengths.as_slice() else {
        return None;
    };
    let blur = lengths.get(2).copied().unwrap_or(0.);
    (blur >= 0.).then_some(BoxShadow {
        offset: [x, y],
        blur,
        spread: lengths.get(3).copied().unwrap_or(0.),
        color: shade?,
        inset,
    })
}

/// `"tnum", "liga" 0, "ss01" on`; `normal` clears. Invalid lists are ignored.
fn font_features(value: &str) -> Option<String> {
    if value == "normal" {
        return Some(String::new());
    }
    let mut list = Vec::new();
    for item in split_value(value, |c| c == ',') {
        let mut parts = item.split_whitespace();
        let tag = parts.next()?.trim_matches(['"', '\'']);
        let on: u16 = match parts.next() {
            None | Some("on") => 1,
            Some("off") => 0,
            Some(n) => n.parse().ok()?,
        };
        if parts.next().is_some() || tag.len() != 4 || !tag.is_ascii() {
            return None;
        }
        list.push(format!("'{tag}' {on}"));
    }
    Some(list.join(", "))
}

fn declarations(
    props: &[(String, String)],
    names: &HashMap<String, String>,
    fonts: &Fonts,
    user: bool,
) -> Paint {
    let mut paint = Paint::default();
    // Invalid values leave the earlier declaration in force.
    fn set<T>(slot: &mut Option<T>, value: Option<T>) {
        if value.is_some() {
            *slot = value;
        }
    }
    for (key, value) in props {
        let v = value.as_str();
        match key.as_str() {
            "color" => set(&mut paint.color, color::parse(v, names)),
            "background" | "background-color" => {
                if let Some(c) = color::parse(v, names) {
                    paint.background = Some(c);
                    if key == "background" {
                        paint.gradient = Some(None);
                    }
                } else if user
                    && key == "background"
                    && let Some(fill) = gradient(v, names)
                {
                    paint.background = Some(Rgba::TRANSPARENT);
                    paint.gradient = Some(Some(fill));
                }
            }
            "background-image" if user => {
                if v == "none" {
                    paint.gradient = Some(None);
                } else if let Some(fill) = gradient(v, names) {
                    paint.gradient = Some(Some(fill));
                }
            }
            "box-shadow" => {
                if v == "none" {
                    paint.shadows = Some(Rc::new([]));
                } else if let Some(shadows) = split_value(v, |c| c == ',')
                    .take(17)
                    .map(|value| box_shadow(value, names))
                    .collect::<Option<Vec<_>>>()
                    .filter(|shadows| shadows.len() <= 16)
                {
                    paint.shadows = Some(shadows.into());
                }
            }
            "border-color" => set(&mut paint.border_color, color::parse(v, names)),
            "border" => {
                if v == "none" || v == "0" {
                    if user {
                        paint.border_width = Some(0.);
                    }
                } else if let Some((width, rest)) = v.split_once(char::is_whitespace)
                    && let Some(width) = pixels(width)
                    && let Some(rest) = rest.trim().strip_prefix("solid")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    if user {
                        paint.border_width = Some(width);
                    }
                    set(&mut paint.border_color, color::parse(rest, names));
                }
            }
            "opacity" => set(&mut paint.opacity, finite(v).map(|v| v.clamp(0., 1.))),
            "transition" => set(&mut paint.transition, Transition::parse(v)),
            "font-family" => set(&mut paint.family, fonts.stack(v)),
            "font-weight" => {
                let weight = match v {
                    "bold" => Some(700.),
                    "normal" => Some(400.),
                    _ => finite(v),
                };
                set(
                    &mut paint.weight,
                    weight.filter(|w| (1. ..=1000.).contains(w)),
                );
            }
            "font-feature-settings" => {
                set(&mut paint.features, font_features(v).map(|f| intern(&f)));
            }
            "font-style" if v == "italic" => paint.italic = Some(true),
            "font-style" if v == "normal" => paint.italic = Some(false),
            "font-size" => {
                if let Some(n) = pixels(v) {
                    paint.glyph_size = Some(n);
                    if user {
                        paint.text_size = Some(n);
                    }
                }
            }
            "-gtk-icon-size" => set(&mut paint.icon_size, pixels(v)),
            // Native views own built-in geometry, including per-output scaling.
            "border-radius" if user => set(&mut paint.radius, pixels(v)),
            "border-width" if user => set(&mut paint.border_width, pixels(v)),
            "min-width" if user => set(&mut paint.min_width, pixels(v)),
            "min-height" if user => set(&mut paint.min_height, pixels(v)),
            "padding" if user => {
                let Some(ns) = v.split_whitespace().map(pixels).collect::<Option<Vec<_>>>() else {
                    continue;
                };
                set(
                    &mut paint.padding,
                    match *ns.as_slice() {
                        [a] => Some([a; 4]),
                        [y, x] => Some([y, x, y, x]),
                        [t, x, b] => Some([t, x, b, x]),
                        [t, r, b, l] => Some([t, r, b, l]),
                        _ => None,
                    },
                );
            }
            _ => {}
        }
    }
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
        fonts: &Fonts,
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
            paint.shadows = None;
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
        let f = font_features;
        assert_eq!(f("\"tnum\"").unwrap(), "'tnum' 1");
        assert_eq!(
            f("\"tnum\", 'liga' off, \"ss01\" 2").unwrap(),
            "'tnum' 1, 'liga' 0, 'ss01' 2"
        );
        assert_eq!(f("normal").unwrap(), "");
        assert_eq!(f("tn"), None);
        assert_eq!(f("\"tnum\" x"), None);
    }

    #[test]
    fn shipped_shadows_cascade_by_state_with_an_explicit_user_reset() {
        let names = HashMap::new();
        let fonts = Fonts::default();
        let base = Sheet::parse(
            ".island-surface, .compact-pill { box-shadow: 0 3px 10px black, inset 0 1px white; }
             .island-expanded .compact-pill { box-shadow: inset 0 1px white; }",
            true,
        );
        let mut rules = Rules::default();
        rules.add(&base, &names, &fonts, false);
        let compact = "box.island-surface button.compact-pill";
        let expanded = "box.island-surface.island-expanded button.compact-pill";
        let lock = "window.mithshell-lock.scale-medium contents box.island-surface.lock-card";
        let shadows = |rules: &Rules, path| rules.lookup(path).shadows;
        assert!(shadows(&rules, compact).unwrap().iter().any(|s| !s.inset));
        assert!(shadows(&rules, expanded).unwrap().iter().all(|s| s.inset));
        assert!(shadows(&rules, lock).is_none());

        let user = Sheet::parse(
            ".compact-pill { box-shadow: none; } .lock-card { box-shadow: 1px 0 red; }",
            true,
        );
        rules.add(&user, &names, &fonts, true);
        assert!(shadows(&rules, expanded).unwrap().is_empty());
        assert_eq!(shadows(&rules, lock).unwrap().len(), 1);
    }

    #[test]
    fn gradients_lay_out_corners_pixels_and_implied_stops() {
        let parse = |value| gradient(value, &HashMap::new());
        let value = parse(
            "linear-gradient(to top left, red -10px, rgba(40, 80, 120, .5), blue 60% 80%, white 120%)",
        )
        .unwrap();
        assert_eq!(value.direction, Direction::Corner(-1., -1.));
        assert_eq!(value.stops.len(), 5);
        assert_eq!(value.stops[0].1, Some(Position::Pixels(-10.)));
        assert_eq!(value.stops[1].1, None);
        assert!((value.stops[1].0.a - 0.5).abs() < 0.004);
        assert_eq!(value.stops[2].0, value.stops[3].0);
        // A 30x40 box: the line toward a corner is perpendicular to the other diagonal.
        let laid = value.layout([30., 40.]);
        let length = 2. * 30. * 40. / 50.;
        let (first, last) = (-10. / length, 1.2);
        let positions: Vec<_> = [first, (first + 0.6) / 2., 0.6, 0.8, last]
            .map(|t: f32| (t - first) / (last - first))
            .into();
        for ((actual, _), expected) in laid.stops().iter().zip(positions) {
            assert!((actual - expected).abs() < 1e-4, "{actual} {expected}");
        }
        assert!(parse("linear-gradient(red, url(image))").is_none());
        let plain = parse("linear-gradient(red, lime, blue)").unwrap();
        let laid = plain.layout([10., 10.]);
        assert_eq!(laid.stops()[1].0, 0.5);
        // Only a gradient that doesn't depend on the box goes under the border and inset shadows.
        assert!(value.background().is_none());
        assert!(
            parse("linear-gradient(red 4px, blue)")
                .unwrap()
                .background()
                .is_none()
        );
        let (angle, stops) = plain.background().unwrap();
        assert_eq!(angle, std::f32::consts::PI);
        assert_eq!(stops.iter().map(|s| s.0).collect::<Vec<_>>(), [0., 0.5, 1.]);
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
        rules.add(&sheet, &HashMap::new(), &Fonts::default(), true);
        let button = rules.lookup("button");
        let gradient = button.gradient.unwrap().unwrap();
        assert_eq!(gradient.direction, Direction::Degrees(90.));
        assert_eq!(gradient.stops[0].1, Some(Position::Fraction(0.2)));
        assert_eq!(gradient.stops[1].1, Some(Position::Fraction(0.8)));
        let shadows = button.shadows.unwrap();
        assert_eq!(shadows.len(), 2);
        assert!(shadows[0].inset);
        assert_eq!(shadows[0].offset[1], -2.);
        assert_eq!(shadows[1].spread, 1.);
        let cleared = rules.lookup("button.clear");
        assert_eq!(cleared.gradient, Some(None));
        assert_eq!(cleared.background, Some(super::super::rgb(0xffff00)));
        assert!(cleared.shadows.unwrap().is_empty());
        let reset = rules.lookup("button.reset");
        assert_eq!(reset.background, Some(super::super::rgb(0x123456)));
        assert_eq!(reset.gradient, Some(None));
    }
}
