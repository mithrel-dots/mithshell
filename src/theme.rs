use std::{
    cell::Cell,
    collections::HashMap,
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::{Context, Result};
use material_colors::{
    color::Argb,
    dynamic_color::Variant,
    image::{FilterType, ImageReader},
    scheme::Scheme,
    theme::ThemeBuilder,
};
use serde::{Deserialize, Serialize};

use crate::{
    config::{
        DEFAULT_SOURCE_COLOR, PaletteEngine, ThemeConfig, ThemeMode, ThemeSource, ThemeVariant,
        expand_home, gtk_user_css_path, state_dir,
    },
    state::Palette,
};

pub(crate) mod css;
#[cfg(feature = "gpui-shell")]
pub(crate) mod desktop;

const OVERRIDE_FILE: &str = "theme.toml";
const PALETTE_FILE: &str = "palette.json";

/// Main-thread request ordering: workers only calculate; the current result
/// alone may publish to disk and update the UI, in that same serial callback.
#[derive(Default)]
pub(crate) struct Generation(Cell<u64>);

impl Generation {
    pub(crate) fn next(&self) -> u64 {
        let next = self
            .0
            .get()
            .checked_add(1)
            .expect("worker generation exhausted");
        self.0.set(next);
        next
    }

    pub(crate) fn accepts(&self, generation: u64) -> bool {
        self.0.get() == generation
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeOverride {
    pub source: ThemeSource,
    pub mode: ThemeMode,
}

pub fn generate(config: &ThemeConfig) -> Result<Palette> {
    if config.engine == PaletteEngine::Gtk {
        static WARNED: AtomicBool = AtomicBool::new(false);
        let path = gtk_user_css_path()?;
        match fs::read_to_string(&path)
            .ok()
            .and_then(|css| gtk_palette_from_css(&css))
        {
            Some(palette) => return Ok(palette),
            None if !WARNED.swap(true, Ordering::Relaxed) => log::warn!(
                "theme.engine = \"gtk\": no usable @define-color in {}; using material",
                path.display()
            ),
            None => {}
        }
    }
    let source = source_color(&config.source)?;
    let theme = ThemeBuilder::with_source(source)
        .variant(variant(config.variant))
        .build();
    let scheme = match config.mode {
        ThemeMode::Dark => &theme.schemes.dark,
        ThemeMode::Light => &theme.schemes.light,
    };
    Ok(palette(source, config.mode, scheme))
}

/// Role map over the named colours matugen/wallust write into gtk.css.
/// Mode follows the window background's luminance. `None` if no role matched.
fn gtk_palette_from_css(css: &str) -> Option<Palette> {
    let raw = css::Sheet::parse(css, false).names;
    let colors: HashMap<_, _> = raw
        .keys()
        .filter_map(|name| {
            Some((
                name.as_str(),
                normalize_hex(&resolve_alias(&raw, name, 0)?)?,
            ))
        })
        .collect();
    let find = |names: &[&str]| names.iter().find_map(|name| colors.get(name).cloned());
    let found_surface = find(&["window_bg_color", "theme_bg_color"]);
    let mut used = found_surface.is_some();
    let surface = found_surface.unwrap_or_else(|| "#141318".to_owned());
    let luma = (1..7)
        .step_by(2)
        .map(|i| u32::from_str_radix(&surface[i..i + 2], 16).unwrap_or(0))
        .zip([299, 587, 114])
        .map(|(c, w)| c * w)
        .sum::<u32>();
    let light = luma > 128_000;
    // Fallbacks are (dark, light) so a missing role never pairs light text with a light surface.
    let mut get = |names: &[&str], dark: &str, bright: &str| {
        let color = find(names);
        used |= color.is_some();
        color.unwrap_or_else(|| (if light { bright } else { dark }).to_owned())
    };
    let on_primary = get(
        &["accent_fg_color", "theme_selected_fg_color"],
        "#ffffff",
        "#ffffff",
    );
    let outline = get(&["borders", "unfocused_borders"], "#79747e", "#79747e");
    let accent = get(
        &["accent_color"],
        DEFAULT_SOURCE_COLOR,
        DEFAULT_SOURCE_COLOR,
    );
    let palette = Palette {
        source: "gtk-theme".to_owned(),
        mode: if light {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        },
        primary: get(
            &["accent_color", "theme_selected_bg_color"],
            DEFAULT_SOURCE_COLOR,
            DEFAULT_SOURCE_COLOR,
        ),
        on_primary: on_primary.clone(),
        primary_container: get(
            &["accent_bg_color", "accent_color"],
            DEFAULT_SOURCE_COLOR,
            DEFAULT_SOURCE_COLOR,
        ),
        on_primary_container: on_primary,
        secondary: accent.clone(),
        tertiary: accent,
        surface,
        surface_container_low: get(&["view_bg_color", "theme_base_color"], "#1d1b20", "#f7f2fa"),
        surface_container: get(
            &["headerbar_bg_color", "window_bg_color"],
            "#211f26",
            "#f3edf7",
        ),
        surface_container_high: get(
            &["popover_bg_color", "headerbar_bg_color"],
            "#2b2930",
            "#ece6f0",
        ),
        on_surface: get(&["window_fg_color", "theme_fg_color"], "#e6e0e9", "#1d1b20"),
        on_surface_variant: get(
            &["insensitive_fg_color", "view_fg_color"],
            "#cac4d0",
            "#49454f",
        ),
        outline: outline.clone(),
        outline_variant: outline,
        error: get(&["error_color"], "#ffb4ab", "#b3261e"),
    };
    used.then_some(palette)
}

fn resolve_alias(raw: &HashMap<String, String>, name: &str, depth: u8) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let value = raw.get(name)?;
    match value.strip_prefix('@') {
        Some(alias) => resolve_alias(raw, alias, depth + 1),
        None => Some(value.clone()),
    }
}

fn normalize_hex(value: &str) -> Option<String> {
    let digits = value.trim().strip_prefix('#')?;
    if !digits.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    match digits.len() {
        6 => Some(format!("#{}", digits.to_ascii_lowercase())),
        3 => Some(format!(
            "#{}",
            digits
                .chars()
                .flat_map(|c| [c, c])
                .collect::<String>()
                .to_ascii_lowercase()
        )),
        _ => None,
    }
}

pub fn load_override() -> Result<Option<ThemeOverride>> {
    let path = state_dir()?.join(OVERRIDE_FILE);
    match fs::read_to_string(&path) {
        Ok(contents) => toml::from_str(&contents)
            .with_context(|| format!("failed to parse {}", path.display()))
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

pub fn persist(theme: &ThemeOverride) -> Result<()> {
    commit_override(Some(theme), || Ok(()))
}

pub fn clear_override() -> Result<()> {
    commit_override(None, || Ok(()))
}

pub(crate) fn commit_override(
    theme: Option<&ThemeOverride>,
    before_commit: impl Fn() -> Result<()>,
) -> Result<()> {
    let directory = state_dir()?;
    if let Some(theme) = theme {
        publish_state_file(
            &directory,
            OVERRIDE_FILE,
            toml::to_string_pretty(theme)?.as_bytes(),
            before_commit,
        )?;
        return Ok(());
    }
    let path = directory.join(OVERRIDE_FILE);
    before_commit()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => before_commit(),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

pub fn export_palette(palette: &Palette) -> Result<PathBuf> {
    publish_state_file(
        &state_dir()?,
        PALETTE_FILE,
        &serde_json::to_vec_pretty(palette)?,
        || Ok(()),
    )
}

fn publish_state_file(
    directory: &Path,
    name: &str,
    contents: &[u8],
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<PathBuf> {
    fs::create_dir_all(directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let destination = directory.join(name);
    let is_override = name == OVERRIDE_FILE;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if is_override {
        options.mode(0o600);
    }
    // CLI and daemon writes can overlap, so each publish needs its own temporary file.
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut file) = loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temporary = directory.join(format!(".{name}.{}.{sequence}.tmp", std::process::id()));
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to create {}", temporary.display()));
            }
        }
    };
    let result = (|| -> Result<()> {
        file.write_all(contents)
            .with_context(|| format!("failed to write {}", temporary.display()))?;
        if is_override {
            file.sync_all()
                .with_context(|| format!("failed to sync {}", temporary.display()))?;
        }
        // Staging may have used up the request's time budget.
        before_commit()?;
        fs::rename(&temporary, &destination)
            .with_context(|| format!("failed to publish {}", destination.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(destination)
}

fn source_color(source: &ThemeSource) -> Result<Argb> {
    match source {
        ThemeSource::Color { value } => Argb::from_str(value)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("invalid source color `{value}`")),
        ThemeSource::Image { path } => {
            let path = expand_home(path.clone());
            let read_error = || format!("failed to read theme image {}", path.display());
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .with_context(read_error)?;
            let metadata = file.metadata().with_context(read_error)?;
            anyhow::ensure!(
                metadata.is_file() && metadata.len() <= 256 * 1024 * 1024,
                "{}: expected a regular image file of at most 256 MiB",
                read_error()
            );
            let mut reader = image::ImageReader::new(std::io::BufReader::new(file));
            if let Ok(format) = image::ImageFormat::from_path(&path) {
                reader.set_format(format);
            }
            let mut reader = reader.with_guessed_format().with_context(read_error)?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            limits.max_alloc = Some(256 * 1024 * 1024);
            reader.limits(limits);
            // material-colors' reader panics on decode errors, even in release.
            let decoded = reader.decode().with_context(read_error)?;
            let mut image = material_colors::image::Image::new(decoded.into_rgba8());
            image.resize(128, 128, FilterType::Lanczos3);
            Ok(ImageReader::extract_color(&image))
        }
    }
}

fn variant(value: ThemeVariant) -> Variant {
    match value {
        ThemeVariant::TonalSpot => Variant::TonalSpot,
        ThemeVariant::Content => Variant::Content,
        ThemeVariant::Expressive => Variant::Expressive,
        ThemeVariant::Fidelity => Variant::Fidelity,
        ThemeVariant::FruitSalad => Variant::FruitSalad,
        ThemeVariant::Monochrome => Variant::Monochrome,
        ThemeVariant::Neutral => Variant::Neutral,
        ThemeVariant::Rainbow => Variant::Rainbow,
        ThemeVariant::Vibrant => Variant::Vibrant,
    }
}

fn palette(source: Argb, mode: ThemeMode, scheme: &Scheme) -> Palette {
    Palette {
        source: hex(source),
        mode,
        primary: hex(scheme.primary),
        on_primary: hex(scheme.on_primary),
        primary_container: hex(scheme.primary_container),
        on_primary_container: hex(scheme.on_primary_container),
        secondary: hex(scheme.secondary),
        tertiary: hex(scheme.tertiary),
        surface: hex(scheme.surface),
        surface_container_low: hex(scheme.surface_container_low),
        surface_container: hex(scheme.surface_container),
        surface_container_high: hex(scheme.surface_container_high),
        on_surface: hex(scheme.on_surface),
        on_surface_variant: hex(scheme.on_surface_variant),
        outline: hex(scheme.outline),
        outline_variant: hex(scheme.outline_variant),
        error: hex(scheme.error),
    }
}

fn hex(color: Argb) -> String {
    format!("#{:02x}{:02x}{:02x}", color.red, color.green, color.blue)
}

pub fn apply_override(config: &mut ThemeConfig, override_theme: ThemeOverride) {
    config.source = override_theme.source;
    config.mode = override_theme.mode;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_a_cannot_publish_after_fast_b_or_replace_latest_error() {
        let generations = Generation::default();
        let a = generations.next();
        let b = generations.next();
        let mut published = Vec::new();
        // Completion order is deliberately reversed, without timing or I/O.
        for (generation, value) in [(b, "B"), (a, "A")] {
            if generations.accepts(generation) {
                published.push(value);
            }
        }
        assert_eq!(published, ["B"]);
        let failed = generations.next();
        assert!(generations.accepts(failed));
        assert!(
            !generations.accepts(b),
            "a failed new request must not revive an old result"
        );
    }

    #[test]
    fn light_gtk_css_without_foreground_gets_dark_text() {
        let p = gtk_palette_from_css("@define-color window_bg_color #fafafa;").unwrap();
        assert_eq!(p.mode, ThemeMode::Light);
        assert_eq!(p.on_surface, "#1d1b20");
        let d = gtk_palette_from_css("@define-color window_bg_color #101010;").unwrap();
        assert_eq!(d.on_surface, "#e6e0e9");
    }

    #[test]
    fn generates_expected_material_roles() {
        let palette = generate(&ThemeConfig::default()).unwrap();
        assert!(palette.primary.starts_with('#'));
        assert_ne!(palette.primary, palette.on_primary);
        assert_eq!(palette.mode, ThemeMode::Dark);
    }

    #[test]
    fn gtk_css_maps_a_matugen_palette_and_rejects_unusable_files() {
        let css = "/* matugen */\n@define-color accent_color #FFB59A;\n@define-color accent_bg_color @accent_color;\n@define-color window_bg_color #1A110E; @define-color window_fg_color #F1DFD9;\nbutton { color: blue; }";
        let palette = gtk_palette_from_css(css).unwrap();
        assert_eq!(palette.primary, "#ffb59a");
        assert_eq!(palette.primary_container, "#ffb59a");
        assert_eq!(palette.surface, "#1a110e");
        assert_eq!(palette.on_surface, "#f1dfd9");
        assert_eq!(palette.mode, ThemeMode::Dark);
        let light = gtk_palette_from_css("@define-color window_bg_color #fff;").unwrap();
        assert_eq!(light.mode, ThemeMode::Light);
        assert!(gtk_palette_from_css("button { opacity: 0.5; }").is_none());
        assert!(gtk_palette_from_css("@define-color a @b; @define-color b @a;").is_none());
    }

    #[test]
    fn formats_argb_as_css_rgb() {
        assert_eq!(hex(Argb::new(255, 10, 132, 255)), "#0a84ff");
    }

    #[test]
    fn image_source_reports_decode_errors_and_preserves_extracted_color() {
        let (fd, path) = glib::file_open_tmp(Some("mithshell-theme-XXXXXX")).unwrap();
        let mut file = fs::File::from(fd);
        let source = ThemeSource::Image { path: path.clone() };
        // PPM without an extension tests content-based format detection.
        file.write_all(b"P6\n1 1\n255\n\x10\x98\x44").unwrap();
        assert_eq!(hex(source_color(&source).unwrap()), "#109844");
        for invalid in [
            &b"\x89PNG\r\n\x1a\ntruncated"[..],
            &b"P6\n8193 1\n255\n"[..],
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(source_color(&source).is_err());
        }
        fs::remove_file(&path).unwrap();
        assert_eq!(
            source_color(&source).unwrap_err().to_string(),
            format!("failed to read theme image {}", path.display())
        );
    }
}
