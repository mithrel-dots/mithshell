//! Paint elements with the shell's CSS class names. A path lists semantic ancestors and ends at
//! the element being painted, e.g.
//! `box.island-surface progressbar.osd-progress trough progress`.
//! Use only widget/state names in paths, never labels or service-provided IDs.
//! `apply` goes **after** the element's native default styles. Rune text inherits nothing: use
//! `text`, which resolves color and font through the path's ancestors as CSS does. A shape can
//! resolve a color with `foreground`; chrome icons use `chrome`.
mod cascade;
mod color;
mod hover;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io::ErrorKind,
    path::Path,
    rc::Rc,
    sync::LazyLock,
};

use rune::{El, tok::Family, tok::TextStyle};

use super::{
    icons::{self, Icon},
    ui,
};
use crate::{
    config::{IconStyle, colors_css_path},
    state::{Palette, TrayItem},
    theme::css::Sheet,
};
use cascade::{Paint, Rules};
pub(super) use color::{Rgba, rgb, rgba};
pub(super) use hover::{BorderFade, hover};

// GTK styles individual labels; give shell-generated plain text the same default.
const ROOT_FONTS: &str = r#"
.island-surface, .circle-surface, .notification-toast, .voice-surface {
    font-family: "Monocraft", "JetBrainsMono Nerd Font", monospace;
}
.voice-transcript { font-family: sans-serif; }
.search-content { font-family: "Inter", sans-serif; color: @ms_on_surface; }
.circle-surface.overview-circle { font-family: "Adwaita Sans", "Inter", sans-serif; }
"#;
// The native lock uses solid surfaces and its system UI face for controls.
const LOCK_DEFAULTS: &str = r#"
.island-surface.lock-card { background: @ms_surface_container; }
.lock-info-chip, entry.lock-entry, button.lock-power-button {
    font-family: ".SystemUIFont";
    font-weight: normal;
}
.lock-info-chip, entry.lock-entry { background: @ms_surface_low; }
entry.lock-entry image { color: @ms_primary; }
button.lock-power-button { color: @ms_on_surface; background: @ms_surface_high; }
"#;
static BASE: LazyLock<Sheet> = LazyLock::new(|| {
    Sheet::parse(
        &[
            ROOT_FONTS,
            include_str!("style.css"),
            include_str!("island.css"),
            LOCK_DEFAULTS,
            super::desktop_widgets::DEFAULT_CSS,
        ]
        .join("\n"),
        true,
    )
});

struct Styles {
    fonts: Fonts,
    user: Sheet,
    icons: IconStyle,
    palette: Rc<Palette>,
    rules: Rules,
    paints: HashMap<String, Rc<Paint>>,
    texts: HashMap<String, Rc<Paint>>,
}

thread_local! {
    static STYLES: RefCell<Option<Styles>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Styles) -> R) -> R {
    STYLES.with(|styles| f(styles.borrow_mut().as_mut().expect("styles are installed")))
}

/// Installed family names by lower-case name, with CSS generics resolved by fontconfig.
#[derive(Default)]
struct Fonts(HashMap<String, String>);

impl Fonts {
    fn system() -> Self {
        let list = std::process::Command::new("fc-list")
            .args([":", "family"])
            .output()
            .map(|found| found.stdout)
            .unwrap_or_default();
        // A family's names in every language share a line. Fontconfig escapes "-" and ",".
        let mut names: HashMap<_, _> = String::from_utf8_lossy(&list)
            .split(['\n', ','])
            .map(|name| name.replace('\\', ""))
            .map(|name| (name.to_lowercase(), name))
            .collect();
        // GPUI's name for the face of text without a family. Rune brings its own.
        names.insert(".systemuifont".into(), "Inter".into());
        for generic in ["monospace", "sans-serif", "serif"] {
            if let Ok(found) = std::process::Command::new("fc-match")
                .args(["-f", "%{family[0]}", generic])
                .output()
                && let Ok(family) = String::from_utf8(found.stdout)
                && !family.is_empty()
            {
                names.insert(generic.into(), family);
            }
        }
        Self(names)
    }

    /// The installed families of a CSS list, as a list Rune tries in order.
    fn stack(&self, list: &str) -> Option<&'static str> {
        let families: Vec<_> = svgtypes::parse_font_families(list)
            .ok()?
            .into_iter()
            .filter_map(|family| {
                let name = match family {
                    svgtypes::FontFamily::Named(name) => name,
                    generic => generic.to_string(),
                };
                self.0.get(&name.to_lowercase()).map(String::as_str)
            })
            .collect();
        match families[..] {
            [] => None,
            // Rune takes a list without a comma as one literal name, quotes included.
            [name] if !name.contains(',') => Some(intern(name)),
            _ => Some(intern(&format!("\"{}\"", families.join("\", \"")))),
        }
    }
}

/// Rune's text styles hold `&'static str`. A style sheet only has a handful of distinct values.
fn intern(text: &str) -> &'static str {
    thread_local! {
        static NAMES: RefCell<HashSet<&'static str>> = RefCell::default();
    }
    NAMES.with(|names| {
        let mut names = names.borrow_mut();
        names.get(text).copied().unwrap_or_else(|| {
            let name: &'static str = Box::leak(text.into());
            names.insert(name);
            name
        })
    })
}

/// Install or reload colors.css next to the *selected* config, even if the
/// palette didn't change. Removing the file drops its entire provider.
pub(super) fn install(config: &Path, engine: &Palette, icons: IconStyle) {
    let path = colors_css_path(config);
    let user = match Sheet::load_user(&path) {
        Ok(sheet) => sheet,
        Err(err) => {
            if err.kind() != ErrorKind::NotFound {
                log::warn!("{}: {err}", path.display());
            }
            Sheet::default()
        }
    };
    install_sheet(engine, user, icons, Fonts::system());
    ui::refresh();
}

fn install_sheet(engine: &Palette, user: Sheet, icons: IconStyle, fonts: Fonts) {
    let (palette, rules) = compile(engine, &user, &fonts);
    STYLES.with(|styles| {
        *styles.borrow_mut() = Some(Styles {
            fonts,
            user,
            icons,
            palette: Rc::new(palette),
            rules,
            paints: HashMap::new(),
            texts: HashMap::new(),
        });
    });
}

/// Built-in styles with the default palette, for tests of views.
#[cfg(test)]
pub(super) fn install_for_test() {
    let engine = crate::theme::generate(&crate::config::ThemeConfig::default()).unwrap();
    install_sheet(
        &engine,
        Sheet::default(),
        IconStyle::Symbolic,
        Fonts::default(),
    );
}

/// Called once in the accepted palette commit; IPC and palette.json retain
/// the engine's values, as in GTK. Only paints see the user CSS overlay.
pub(super) fn set_palette(engine: &Palette) {
    with(|styles| {
        let (palette, rules) = compile(engine, &styles.user, &styles.fonts);
        styles.palette = Rc::new(palette);
        styles.rules = rules;
        styles.paints.clear();
        styles.texts.clear();
    });
    ui::refresh();
}

fn compile(engine: &Palette, user: &Sheet, fonts: &Fonts) -> (Palette, Rules) {
    let mut effective = engine.clone();
    let mut roles = [
        ("ms_primary", &mut effective.primary),
        ("ms_on_primary", &mut effective.on_primary),
        ("ms_primary_container", &mut effective.primary_container),
        (
            "ms_on_primary_container",
            &mut effective.on_primary_container,
        ),
        ("ms_secondary", &mut effective.secondary),
        ("ms_tertiary", &mut effective.tertiary),
        ("ms_surface", &mut effective.surface),
        ("ms_surface_low", &mut effective.surface_container_low),
        ("ms_surface_container", &mut effective.surface_container),
        ("ms_surface_high", &mut effective.surface_container_high),
        ("ms_on_surface", &mut effective.on_surface),
        ("ms_on_surface_variant", &mut effective.on_surface_variant),
        ("ms_outline", &mut effective.outline),
        ("ms_outline_variant", &mut effective.outline_variant),
        ("ms_error", &mut effective.error),
    ];
    let mut names: HashMap<_, _> = roles
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    // A few of the shell's GTK rules use the original GTK names directly.
    for (gtk, role) in [
        ("window_bg_color", "ms_surface"),
        ("window_fg_color", "ms_on_surface"),
        ("accent_color", "ms_primary"),
        ("borders", "ms_outline"),
        ("error_color", "ms_error"),
        ("ms_surface_container_low", "ms_surface_low"),
    ] {
        names.insert(gtk.into(), format!("@{role}"));
    }
    names.extend(user.names.clone());
    for (name, value) in &mut roles {
        if user.names.contains_key(*name)
            && let Some(color) = color::parse(&names[*name], &names)
        {
            **value = color.hex();
        }
    }
    // Resolve the entire provider before restoring engine values for invalid
    // definitions so a cycle cannot resolve differently based on role order.
    for (name, value) in roles {
        names.insert(name.into(), value.clone());
    }
    let mut rules = Rules::default();
    rules.add(&BASE, &names, fonts, false);
    rules.add(user, &names, fonts, true);
    (effective, rules)
}

fn paint(path: &str) -> Rc<Paint> {
    with(|styles| {
        if let Some(found) = styles.paints.get(path) {
            return Rc::clone(found);
        }
        let found = Rc::new(styles.rules.lookup(path));
        styles.paints.insert(path.into(), Rc::clone(&found));
        found
    })
}

/// `paint` with color and font inherited from the path's ancestors.
fn inherited(path: &str) -> Rc<Paint> {
    if let Some(found) = with(|styles| styles.texts.get(path).cloned()) {
        return found;
    }
    let mut result = Paint::default();
    let mut end = 0;
    for node in path.split_whitespace() {
        end += path[end..].find(node).unwrap_or(0) + node.len();
        result.inherit(&paint(&path[..end]));
    }
    let result = Rc::new(result);
    with(|styles| styles.texts.insert(path.into(), Rc::clone(&result)));
    result
}

/// Effective role colors, including user @define-color overrides.
pub(super) fn palette() -> Rc<Palette> {
    with(|styles| styles.palette.clone())
}

/// Apply the box declarations matched by `path`: background, border, shadow, radius, opacity,
/// and the sizes and padding a user style sheet sets.
pub(super) fn apply(path: &str, element: El) -> El {
    paint(path).apply(element)
}

/// A label with the color and font CSS gives it. `size` is the native font size.
pub(super) fn text(path: &str, content: impl rune::IntoTextStr, size: f32) -> El {
    apply(path, rune::text(content))
        .font(font(path, size))
        .color(foreground(path, on_surface()).into())
}

/// `text` with native defaults that only the label's own rules override, not its ancestors'.
pub(super) fn label(
    path: &str,
    content: impl rune::IntoTextStr,
    size: f32,
    weight: f32,
    color: Rgba,
) -> El {
    let lines = line_height(paint(path).text_size.unwrap_or(size));
    label_on_lines(path, content, (size, lines), weight, color)
}

/// `label` with its font size and line height given.
pub(super) fn label_on_lines(
    path: &str,
    content: impl rune::IntoTextStr,
    (size, line_height): (f32, f32),
    weight: f32,
    color: Rgba,
) -> El {
    apply(path, rune::text(content))
        .font(TextStyle {
            line_height,
            ..label_font(path, size, weight)
        })
        .color(paint(path).color.unwrap_or(color).into())
}

/// The font `label` uses.
pub(super) fn label_font(path: &str, size: f32, weight: f32) -> TextStyle {
    let own = paint(path);
    let size = own.text_size.unwrap_or(size);
    TextStyle {
        size,
        weight: own.weight.unwrap_or(weight),
        line_height: line_height(size),
        ..font(path, size)
    }
}

/// `label` with a native font family too, and lines `leading` times the font size apart.
#[allow(clippy::too_many_arguments)] // one more knob than `label`
pub(super) fn label_in(
    family: &str,
    leading: f32,
    path: &str,
    content: impl rune::IntoTextStr,
    size: f32,
    weight: f32,
    color: Rgba,
) -> El {
    let own = paint(path);
    let size = own.text_size.unwrap_or(size);
    let font = TextStyle {
        family: own
            .family
            .or_else(|| with(|styles| styles.fonts.stack(family)))
            .map_or(Family::Sans, Family::Named),
        weight: own.weight.unwrap_or(weight),
        size,
        line_height: size * leading,
        ..font(path, size)
    };
    label(path, content, size, weight, color).font(font)
}

/// The golden ratio, as the shell's layouts were tuned with.
fn line_height(size: f32) -> f32 {
    (size * std::f32::consts::GOLDEN_RATIO).round()
}

/// Only the shadows `path` declares.
pub(super) fn shadows(path: &str, element: El) -> El {
    paint(path).shadows(element)
}

/// What `path` casts outside its box. `clip_rounded` cuts an element's own shadow off, so
/// a clipped surface gets this behind it, at the same bounds.
pub(super) fn cast_shadow(path: &str, bounds: El, radius: f32) -> El {
    paint(path)
        .shadows_where(bounds, |shadow| !shadow.inset)
        .radius(radius)
        .shadow_outside()
}

/// The font a label at `path` uses, for text inputs, rich text and measuring.
pub(super) fn font(path: &str, size: f32) -> TextStyle {
    let paint = inherited(path);
    let size = paint.text_size.unwrap_or(size);
    TextStyle {
        family: paint.family.map_or(Family::Sans, Family::Named),
        features: paint.features.unwrap_or(""),
        italic: paint.italic.unwrap_or(false),
        line_height: line_height(size),
        ..TextStyle::new(size, paint.weight.unwrap_or(400.))
    }
}

fn on_surface() -> Rgba {
    Rgba::parse(&palette().on_surface)
}

/// The text or icon color at `path`, inherited from its ancestors.
pub(super) fn foreground(path: &str, fallback: Rgba) -> Rgba {
    inherited(path).color.unwrap_or(fallback)
}

/// The color `path` itself declares, without its ancestors'.
pub(super) fn color(path: &str) -> Option<Rgba> {
    paint(path).color
}

pub(super) fn background(path: &str, fallback: Rgba) -> Rgba {
    paint(path).background.unwrap_or(fallback)
}

/// The corner radius a style sheet gives `path`.
pub(super) fn radius(path: &str) -> Option<f32> {
    paint(path).radius
}

fn icon_metrics(path: &str, style: IconStyle, size: f32, color: Rgba) -> (f32, Rgba) {
    let paint = paint(path);
    let size = match style {
        IconStyle::Glyph => paint.glyph_size.or(paint.icon_size),
        IconStyle::Symbolic => paint.icon_size,
    }
    .unwrap_or(size);
    (size, paint.color.unwrap_or(color))
}

/// Foreign icons keep their application-provided identity in either chrome mode.
pub(super) fn foreign(
    name: Option<&str>,
    fallback: Icon,
    path: &str,
    size: f32,
    color: Rgba,
) -> icons::NativeIcon {
    let (size, color) = icon_metrics(path, IconStyle::Symbolic, size, color);
    icons::foreign(name, fallback, size, color)
}

pub(super) fn tray(item: &TrayItem, path: &str, size: f32, color: Rgba) -> icons::NativeIcon {
    let (size, color) = icon_metrics(path, IconStyle::Symbolic, size, color);
    icons::tray(item, size, color)
}

/// Match the real glyph label or symbolic image. `classes` is a CSS suffix,
/// e.g. ".osd-icon", or "" when the icon inherits a button's size and tint.
pub(super) fn chrome(
    icon: Icon,
    parent: &str,
    classes: &str,
    size: f32,
    color: Rgba,
) -> icons::NativeIcon {
    let (style, node) = if with(|styles| styles.icons) == IconStyle::Glyph && icons::has_glyph(icon)
    {
        (IconStyle::Glyph, "label.icon-glyph")
    } else {
        (IconStyle::Symbolic, "image")
    };
    let (size, color) = icon_metrics(parent, style, size, color);
    let (size, color) = icon_metrics(&format!("{parent} {node}{classes}"), style, size, color);
    icons::chrome(icon, style, size, color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ThemeConfig, theme};

    #[test]
    fn user_provider_beats_builtin_specificity_but_does_not_replace_the_engine_palette() {
        let base = theme::generate(&ThemeConfig::default()).unwrap();
        let user = Sheet::parse(
            r#"
            /* leading comment */ @define-color ms_surface_low #abcd;
            @define-color custom alpha(@ms_primary, 0.5);
            .compact-clock { color: red; font-family: Missing, Installed, monospace; }
            .island-surface > button .compact-clock { color: @custom; }
            label { font-size: 25px; }
            @media (imaginary) { .compact-clock { color: yellow; } }
        "#,
            true,
        );
        let fonts = Fonts(HashMap::from([
            ("installed".into(), "Installed".into()),
            ("monospace".into(), "Concrete Mono".into()),
        ]));
        let (effective, rules) = compile(&base, &user, &fonts);
        assert_eq!(effective.surface_container_low, "#aabbccdd");
        assert_ne!(effective.surface_container_low, base.surface_container_low);
        let clock = rules.lookup("box.island-surface button.compact-pill label.compact-clock");
        assert_eq!(clock.color.unwrap().a, 0.5);
        assert_eq!(clock.family.unwrap(), "\"Installed\", \"Concrete Mono\"");
        assert_eq!(fonts.stack("Missing, Installed"), Some("Installed"));
        assert_eq!(clock.text_size, Some(25.));
        let clock = rules.lookup("box.island-surface grid button label.compact-clock");
        assert_eq!(clock.color.unwrap(), rgb(0xff0000));
    }

    #[test]
    fn cyclic_roles_keep_both_engine_values_and_unsupported_rules_do_not_leak() {
        let base = theme::generate(&ThemeConfig::default()).unwrap();
        let user = Sheet::parse(
            r#"
            @define-color ms_primary @ms_surface;
            @define-color ms_surface @ms_primary;
            /* @define-color ms_error red; */
            @media (prefers-color-scheme: dark) { label { color: white; } }
            @keyframes pulse { from { color: white; } to { color: white; } }
            .label + label, label[foo] { color: white; }
            label { color: blue; color: /* valid */ red; }
            label { color: unsupported(0); margin: 500px; }
            button:is(.a, .ignored, .c) { color: white; }
            label.ignored { color: white !important; }
        "#,
            true,
        );
        let (effective, rules) = compile(&base, &user, &Fonts::default());
        assert_eq!(effective.primary, base.primary);
        assert_eq!(effective.surface, base.surface);
        assert_eq!(effective.error, base.error);
        assert_eq!(rules.lookup("box label.ignored").color, Some(rgb(0xff0000)));
    }

    #[test]
    fn state_specificity_source_order_and_solid_icon_sizes_are_per_node() {
        let sheet = Sheet::parse(
            r#"
            button { -gtk-icon-size: 10px; }
            button.icon:hover { -gtk-icon-size: 11px; }
            button#close.icon { -gtk-icon-size: 12px; }
            button#close.icon { -gtk-icon-size: 14px; border: 2px solid #123; }
            .icon { -gtk-icon-size: 100px; font-size: 17px; }
        "#,
            true,
        );
        let mut rules = Rules::default();
        rules.add(&sheet, &HashMap::new(), &Fonts::default(), true);
        let close = rules.lookup("box button#close.icon:hover");
        assert_eq!(close.icon_size, Some(14.));
        assert_eq!(close.glyph_size, Some(17.));
        assert_eq!(close.border_width, Some(2.));
        assert_eq!(rules.lookup("box button.icon:hover").icon_size, Some(11.));
        assert_eq!(rules.lookup("box button.icon").icon_size, Some(100.));
        assert_eq!(rules.lookup("box button.icon label").icon_size, None);
    }

    #[test]
    fn labels_inherit_color_and_font_but_not_boxes() {
        let engine = theme::generate(&ThemeConfig::default()).unwrap();
        let user = Sheet::parse(
            ".outer { color: red; font-weight: bold; background: blue; font-size: 20px; }
             .outer label.own { color: lime; }",
            true,
        );
        install_sheet(&engine, user, IconStyle::Symbolic, Fonts::default());
        assert_eq!(foreground("box.outer box label", rgb(0)), rgb(0xff0000));
        assert_eq!(foreground("box.outer box label.own", rgb(0)), rgb(0x00ff00));
        let font = font("box.outer box label", 12.);
        assert_eq!((font.size, font.weight), (20., 700.));
        assert_eq!(background("box.outer box label", rgb(7)), rgb(7));
    }
}
