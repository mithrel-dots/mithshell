//! Paint GPUI controls with the shell's GTK class names. A path lists semantic
//! ancestors and ends at the element being painted, e.g.
//! `box.island-surface progressbar.osd-progress trough progress`.
//! Use only widget/state names in paths, never labels or service-provided IDs.
//! `apply` goes **after** the element's native default styles. A canvas can
//! resolve a color with `foreground`; chrome icons use `icon_paint`.
mod cascade;
mod hover;

use std::{cell::RefCell, collections::HashMap, io::ErrorKind, path::Path, rc::Rc, sync::LazyLock};

use gpui::{App, FontFallbacks, Global, Pixels, Refineable, Rgba, StyleRefinement, Styled, rgba};
use zed_font_kit::{family_name::FamilyName, source::SystemSource};

use super::icons::{self, Icon, NativeIcon};
use crate::{
    config::{IconStyle, colors_css_path},
    state::{Palette, TrayItem},
    theme::css::Sheet,
};
use cascade::{Paint, Rules};
pub(crate) use hover::{ColorTransition, paint_border};
pub(super) use hover::{paint_hover, paint_pill_border};

// GTK styles individual labels; give shell-generated plain text the same default.
const ROOT_FONTS: &str = r#"
.island-surface, .circle-surface, .notification-toast, .voice-surface {
    font-family: "Monocraft", "JetBrainsMono Nerd Font", monospace;
}
.search-content { font-family: "Inter", sans-serif; color: @ms_on_surface; }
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
    fonts: HashMap<String, String>,
    user: Sheet,
    icons: IconStyle,
    palette: Palette,
    rules: Rules,
    cache: RefCell<HashMap<String, Rc<Paint>>>,
}
impl Global for Styles {}

/// Install or reload colors.css next to the *selected* config, even if the
/// palette didn't change. Removing the file drops its entire provider.
pub(super) fn install(cx: &mut App, config: &Path, engine: &Palette, icons: IconStyle) {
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
    let mut fonts: HashMap<_, _> = cx
        .text_system()
        .all_font_names()
        .into_iter()
        .map(|name| (name.to_lowercase(), name))
        .collect();
    fonts.insert(".systemuifont".into(), ".SystemUIFont".into());
    // GPUI's Linux shaper matches concrete family names, not CSS generics.
    let system = SystemSource::new();
    for (generic, family) in [
        ("monospace", FamilyName::Monospace),
        ("sans-serif", FamilyName::SansSerif),
        ("serif", FamilyName::Serif),
    ] {
        if let Ok(face) = system.select_best_match(&[family], &Default::default())
            && let Ok(font) = face.load()
        {
            fonts.insert(generic.into(), font.family_name());
        }
    }
    let (palette, rules) = compile(engine, &user, &fonts);
    cx.set_global(Styles {
        fonts,
        user,
        icons,
        palette,
        rules,
        cache: Default::default(),
    });
    if icons == IconStyle::Glyph {
        icons::warm_glyph_fonts(cx);
    }
    cx.refresh_windows();
}

/// Called once in the accepted palette commit; IPC and palette.json retain
/// the engine's values, as in GTK. Only paints see the user CSS overlay.
pub(super) fn set_palette(cx: &mut App, engine: &Palette) {
    let styles = cx.global_mut::<Styles>();
    (styles.palette, styles.rules) = compile(engine, &styles.user, &styles.fonts);
    styles.cache.get_mut().clear();
    cx.refresh_windows();
}

fn compile(engine: &Palette, user: &Sheet, fonts: &HashMap<String, String>) -> (Palette, Rules) {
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
            && let Some(color) = color(&names[*name], &names, 0)
        {
            let hex = u32::from(color);
            **value = if color.a == 1. {
                format!("#{:06x}", hex >> 8)
            } else {
                format!("#{hex:08x}")
            };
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

fn color(value: &str, names: &HashMap<String, String>, depth: u8) -> Option<Rgba> {
    if depth > 16 {
        return None;
    }
    let value = value.trim();
    if let Some(key) = value.strip_prefix('@') {
        return color(names.get(key)?, names, depth + 1);
    }
    if value == "transparent" || value == "none" {
        return Some(rgba(0));
    }
    if let Some((function, args)) = value.split_once('(')
        && matches!(function, "alpha" | "shade")
    {
        let (base, factor) = args.strip_suffix(')')?.rsplit_once(',')?;
        let base = color(base, names, depth + 1)?;
        let factor = finite(factor)?;
        if function == "alpha" {
            return Some(base.alpha(base.a * factor));
        }
        let mut hsl = gpui::Hsla::from(base);
        hsl.s = (hsl.s * factor).clamp(0., 1.);
        hsl.l = (hsl.l * factor).clamp(0., 1.);
        return Some(hsl.into());
    }
    let c: svgtypes::Color = value.parse().ok()?;
    Some(rgba(u32::from_be_bytes([c.red, c.green, c.blue, c.alpha])))
}

fn finite(text: &str) -> Option<f32> {
    text.trim().parse::<f32>().ok().filter(|n| n.is_finite())
}

fn font_stack(style: &mut StyleRefinement, stack: &str, fonts: &HashMap<String, String>) {
    let Ok(families) = svgtypes::parse_font_families(stack) else {
        return;
    };
    let mut choices = families.into_iter().filter_map(|family| {
        let name = match family {
            svgtypes::FontFamily::Named(name) => name,
            generic => generic.to_string(),
        };
        fonts.get(&name.to_lowercase())
    });
    let Some(family) = choices.next() else {
        return;
    };
    style.text.font_family = Some(family.clone().into());
    style.text.font_fallbacks = Some(FontFallbacks::from_fonts(choices.cloned().collect()));
}

fn paint(cx: &App, path: &str) -> Rc<Paint> {
    let styles = cx.global::<Styles>();
    let mut cache = styles.cache.borrow_mut();
    if let Some(found) = cache.get(path) {
        return Rc::clone(found);
    }
    let found = Rc::new(styles.rules.lookup(path));
    cache.insert(path.into(), Rc::clone(&found));
    found
}

/// Effective role colors, including user @define-color overrides.
pub fn palette(cx: &App) -> &Palette {
    &cx.global::<Styles>().palette
}

/// Apply matched declarations to a native element (or its hover/focus style).
pub fn apply<T: Styled>(cx: &App, path: &str, mut element: T) -> T {
    element.style().refine(&paint(cx, path).style);
    element
}

pub fn foreground(cx: &App, path: &str, fallback: Rgba) -> Rgba {
    paint(cx, path)
        .style
        .text
        .color
        .map_or(fallback, Into::into)
}

pub fn background(cx: &App, path: &str, fallback: Rgba) -> Rgba {
    paint(cx, path)
        .style
        .background
        .as_ref()
        .and_then(|fill| fill.color()?.as_solid())
        .map_or(fallback, Into::into)
}

/// Pass the returned style, size and tint to `icons::chrome`. Foreign icons
/// can use the tint/size and keep their application-supplied name or path.
pub fn icon_paint(cx: &App, path: &str, size: Pixels, color: Rgba) -> (IconStyle, Pixels, Rgba) {
    let style = cx.global::<Styles>().icons;
    let (size, color) = icon_metrics(cx, path, style, size, color);
    (style, size, color)
}

fn icon_metrics(
    cx: &App,
    path: &str,
    style: IconStyle,
    size: Pixels,
    color: Rgba,
) -> (Pixels, Rgba) {
    let paint = paint(cx, path);
    let size = match style {
        IconStyle::Glyph => paint.glyph_size.or(paint.icon_size),
        IconStyle::Symbolic => paint.icon_size,
    }
    .unwrap_or(size);
    (size, paint.style.text.color.map_or(color, Into::into))
}

/// Foreign icons keep their application-provided identity in either chrome mode.
pub(super) fn foreign(
    cx: &App,
    name: Option<&str>,
    fallback: Icon,
    path: &str,
    size: Pixels,
    color: Rgba,
) -> NativeIcon {
    let (size, color) = icon_metrics(cx, path, IconStyle::Symbolic, size, color);
    icons::foreign(name, fallback, size, color)
}

pub(super) fn tray(cx: &App, item: &TrayItem, path: &str, size: Pixels, color: Rgba) -> NativeIcon {
    let (size, color) = icon_metrics(cx, path, IconStyle::Symbolic, size, color);
    icons::tray(item, size, color)
}

/// Match the real glyph label or symbolic image. `classes` is a CSS suffix,
/// e.g. ".osd-icon", or "" when the icon inherits a button's size and tint.
pub(super) fn chrome(
    cx: &mut App,
    icon: Icon,
    parent: &str,
    classes: &str,
    size: Pixels,
    color: Rgba,
) -> NativeIcon {
    let (style, node) = if cx.global::<Styles>().icons == IconStyle::Glyph
        && icons::glyph_font(icon.glyph(), cx).is_some()
    {
        (IconStyle::Glyph, "label.icon-glyph")
    } else {
        (IconStyle::Symbolic, "image")
    };
    let (size, color) = icon_metrics(cx, parent, style, size, color);
    let path = format!("{parent} {node}{classes}");
    let (size, color) = icon_metrics(cx, &path, style, size, color);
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
        let fonts = HashMap::from([
            ("installed".into(), "Installed".into()),
            ("monospace".into(), "Concrete Mono".into()),
        ]);
        let (effective, rules) = compile(&base, &user, &fonts);
        assert_eq!(effective.surface_container_low, "#aabbccdd");
        assert_ne!(effective.surface_container_low, base.surface_container_low);
        let clock = rules
            .lookup("box.island-surface button.compact-pill label.compact-clock")
            .style
            .text;
        assert_eq!(clock.color.unwrap().a, 0.5);
        assert_eq!(clock.font_family.unwrap().as_str(), "Installed");
        assert_eq!(
            clock.font_fallbacks.unwrap().fallback_list(),
            &["Concrete Mono"]
        );
        assert_eq!(
            clock.font_size.unwrap().to_pixels(gpui::px(16.)),
            gpui::px(25.)
        );
        let clock = rules
            .lookup("box.island-surface grid button label.compact-clock")
            .style
            .text;
        assert_eq!(Rgba::from(clock.color.unwrap()), gpui::rgb(0xff0000));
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
        let (effective, rules) = compile(&base, &user, &HashMap::new());
        assert_eq!(effective.primary, base.primary);
        assert_eq!(effective.surface, base.surface);
        assert_eq!(effective.error, base.error);
        let label = rules.lookup("box label.ignored").style;
        assert_eq!(Rgba::from(label.text.color.unwrap()), gpui::rgb(0xff0000));
        assert_eq!(label.margin, Default::default());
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
        rules.add(&sheet, &HashMap::new(), &HashMap::new(), true);
        let close = rules.lookup("box button#close.icon:hover");
        assert_eq!(close.icon_size, Some(gpui::px(14.)));
        assert_eq!(close.glyph_size, Some(gpui::px(17.)));
        assert_eq!(close.style.border_widths.top, Some(gpui::px(2.).into()));
        assert_eq!(
            rules.lookup("box button.icon:hover").icon_size,
            Some(gpui::px(11.))
        );
        assert_eq!(
            rules.lookup("box button.icon").icon_size,
            Some(gpui::px(100.))
        );
        assert_eq!(rules.lookup("box button.icon label").icon_size, None);
    }
}
