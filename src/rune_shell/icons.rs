//! Native shell chrome and foreign icons. Themed icons decode on a worker into a shared
//! `Pixels`, which wakes the surfaces showing it.
mod glyphs;
mod svg;
mod theme;
mod xpm;

use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{Cursor, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage};
use rune::{El, Pixels, SurfaceFit};

pub(crate) use crate::icon::Icon;
use crate::{
    config::IconStyle,
    state::{TrayIcon, TrayItem},
};
pub(super) use glyphs::has_glyph;
use theme::Theme;

use super::{outputs, styles::Rgba};

const MAX_RENDER_SIDE: i32 = 1024;
const MAX_SOURCE_SIDE: u32 = 8192;
// shortcut: an image stays cached until newer ones push it out, evict on unmount when Rune
// exposes a weak `Pixels`.
const MAX_CACHED: usize = 256;

pub(super) fn foreign(name: Option<&str>, fallback: Icon, size: f32, color: Rgba) -> NativeIcon {
    NativeIcon {
        sources: name
            .filter(|s| s.len() < libc::PATH_MAX as usize)
            .into_iter()
            .map(|s| TrayIcon::Name(s.to_owned()))
            .collect(),
        revision: 0,
        fallback,
        glyph: false,
        circle: None,
        size,
        color,
    }
}

pub(super) fn tray(item: &TrayItem, size: f32, color: Rgba) -> NativeIcon {
    NativeIcon {
        sources: item.icon_choices().cloned().collect(),
        revision: item.icon_revision,
        ..foreign(None, Icon::Executable, size, color)
    }
}

/// An icon beside a tray menu's label.
pub(super) fn menu(icon: &TrayIcon, size: f32, color: Rgba) -> NativeIcon {
    NativeIcon {
        sources: vec![icon.clone()],
        ..foreign(None, Icon::Executable, size, color)
    }
}

pub(super) fn chrome(icon: Icon, style: IconStyle, size: f32, color: Rgba) -> NativeIcon {
    NativeIcon {
        glyph: style == IconStyle::Glyph,
        ..foreign(None, icon, size, color)
    }
}

pub(super) struct NativeIcon {
    sources: Vec<TrayIcon>,
    revision: u64,
    fallback: Icon,
    glyph: bool,
    circle: Option<f32>,
    size: f32,
    color: Rgba,
}

#[derive(Default)]
struct Cache {
    images: HashMap<u64, (Pixels, u64)>,
    clock: u64,
}

impl Cache {
    /// The image for `key`, filled by `load` when it is new.
    fn get(&mut self, key: u64, load: impl FnOnce(Pixels)) -> Pixels {
        self.clock += 1;
        let clock = self.clock;
        if let Some((pixels, used)) = self.images.get_mut(&key) {
            *used = clock;
            return pixels.clone();
        }
        if self.images.len() >= MAX_CACHED {
            let mut ages: Vec<_> = self.images.values().map(|(_, used)| *used).collect();
            ages.sort_unstable();
            let oldest = ages[MAX_CACHED / 4];
            self.images.retain(|_, (_, used)| *used > oldest);
        }
        let pixels = Pixels::new();
        load(pixels.clone());
        self.images.insert(key, (pixels.clone(), clock));
        pixels
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

fn cached(key: impl Hash, load: impl FnOnce(Pixels)) -> Pixels {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    CACHE.with(|cache| cache.borrow_mut().get(hasher.finish(), load))
}

fn fill(pixels: &Pixels, image: RgbaImage) {
    let (width, height) = image.dimensions();
    pixels.set(width, height, image.into_raw());
}

impl NativeIcon {
    /// Resize and crop the image without reloading it at each animation step.
    pub(super) fn in_circle(mut self, diameter: f32) -> Self {
        self.circle = Some(diameter);
        self
    }

    pub(super) fn el(self) -> El {
        let icon = self.fallback;
        let size = self.circle.unwrap_or(self.size);
        let frame = rune::el().size(size, size).role("img").label(icon.label());
        let side = (self.size * outputs::max_scale())
            .round()
            .clamp(1., MAX_RENDER_SIDE as f32) as i32;
        if self.glyph
            && let Some(glyph) = glyphs::outline(icon)
        {
            // Ink wider than the em square overflows the icon's box evenly.
            let drawn = size * glyph.extent;
            let pixels = cached(("glyph", icon.glyph(), side), |pixels| {
                if let Some(image) = glyph.render((side as f32 * glyph.extent).round() as i32) {
                    fill(&pixels, image);
                }
            });
            let inset = (size - drawn) / 2.;
            return frame.child(
                rune::el()
                    .absolute(inset, inset)
                    .size(drawn, drawn)
                    .pixels_fit(&pixels, SurfaceFit::Fit)
                    .pixels_tint(self.color.into()),
            );
        }
        let tint = self.color.bytes();
        let sources = self.sources;
        let pixels = cached((&sources, self.revision, icon, side, tint), |pixels| {
            let sources = sources.clone();
            let work = rune::task::spawn("mithshell-icon", move || {
                let image = load_icon(&sources, icon, side, tint).or_else(|| missing(side, tint));
                if let Some(image) = image {
                    fill(&pixels, image);
                }
            });
            if let Err(error) = work {
                log::error!("cannot decode icons: {error}");
            }
        });
        if self.circle.is_some() {
            frame
                .radius(size / 2.)
                .pixels_fit(&pixels, SurfaceFit::Fill)
        } else {
            frame.pixels_fit(&pixels, SurfaceFit::Fit)
        }
    }
}

/// Marks an icon that neither its application nor the icon theme provides.
fn missing(side: i32, tint: [u8; 4]) -> Option<RgbaImage> {
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M8 3l5 5-5 5-5-5z" fill="none" stroke="black"/></svg>"#;
    svg::render(svg, side, Some(tint))
}

fn load_icon(
    sources: &[TrayIcon],
    fallback: Icon,
    pixels: i32,
    tint: [u8; 4],
) -> Option<RgbaImage> {
    let theme = std::cell::LazyCell::new(Theme::system);
    let named = |name: &str, hint| {
        let path = Path::new(name);
        if path.is_absolute() {
            decode_file(path, open_regular(path)?, pixels, tint)
        } else {
            let (path, file) = theme.lookup(name, hint, pixels)?;
            decode_file(&path, file, pixels, tint)
        }
    };
    sources
        .iter()
        .find_map(|source| {
            if let Some(image) = source
                .name()
                .and_then(|name| named(name.trim(), source.theme_path()))
            {
                return Some(image);
            }
            let (width, height, bytes) = source.pixmap(pixels)?;
            if !crate::tray::valid_pixmap(width, height, bytes.len()) {
                return None;
            }
            let mut rgba = RgbaImage::from_raw(width as u32, height as u32, bytes.to_vec())?;
            for p in rgba.pixels_mut() {
                p.0.rotate_left(1); // SNI network ARGB -> ordinary, straight-alpha RGBA.
            }
            Some(raster(DynamicImage::ImageRgba8(rgba), pixels, None))
        })
        .or_else(|| named(&fallback.symbolic(), None))
}

/// The icon of the application whose windows have this class.
pub(crate) fn application(class: &str, pixels: i32) -> Option<RgbaImage> {
    let lower = class.to_lowercase();
    // Any client chooses its class. Keep it from naming a path.
    let entry = [class, &lower]
        .into_iter()
        .filter(|name| !name.contains('/'))
        .find_map(|name| {
            let file = Path::new("applications").join(format!("{name}.desktop"));
            std::iter::once(glib::user_data_dir())
                .chain(glib::system_data_dirs())
                .find_map(|dir| theme::key_file(open_regular(&dir.join(&file))?))
        });
    let icon = entry.and_then(|entry| entry.string("Desktop Entry", "Icon").ok());
    let names = icon.map(String::from).into_iter().chain(
        [class, &lower]
            .into_iter()
            .filter(|name| !name.contains('/'))
            .map(str::to_owned),
    );
    let sources: Vec<_> = names.map(TrayIcon::Name).collect();
    load_icon(&sources, Icon::Executable, pixels, [200, 200, 200, 255])
}

fn open_regular(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

fn read_bytes(file: File, limit: u64) -> Option<Vec<u8>> {
    if file.metadata().ok()?.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn decode_file(path: &Path, file: File, pixels: i32, tint: [u8; 4]) -> Option<RgbaImage> {
    if !(1..=MAX_RENDER_SIDE).contains(&pixels) {
        return None;
    }
    let bytes = read_bytes(file, 16 * 1024 * 1024)?;
    let filename = path.file_name()?.to_str()?;
    let tint =
        (filename.contains("-symbolic.") || filename.ends_with(".symbolic.png")).then_some(tint);
    if let Ok(format) = image::guess_format(&bytes) {
        // Only codecs with bounded input and frame dimensions. In extended
        // WebP a nested frame can have dimensions independent of the canvas.
        match format {
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::Bmp => {}
            ImageFormat::WebP if matches!(bytes.get(12..16), Some(b"VP8 " | b"VP8L")) => {}
            _ => return None,
        }
        let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        limits.max_image_width = Some(MAX_SOURCE_SIDE);
        limits.max_image_height = Some(MAX_SOURCE_SIDE);
        reader.limits(limits);
        return Some(raster(reader.decode().ok()?, pixels, tint));
    }
    if filename.ends_with(".xpm") {
        return Some(raster(xpm::decode(&bytes)?, pixels, tint));
    }
    svg::render(&bytes, pixels, tint)
}

fn raster(image: DynamicImage, side: i32, tint: Option<[u8; 4]>) -> RgbaImage {
    let mut rgba = image.thumbnail(side as u32, side as u32).into_rgba8();
    recolor(&mut rgba, tint);
    rgba
}

/// Paint a symbolic icon's coverage in `tint`.
fn recolor(image: &mut RgbaImage, tint: Option<[u8; 4]>) {
    let Some([r, g, b, a]) = tint else { return };
    for p in image.pixels_mut() {
        p.0 = [
            r,
            g,
            b,
            ((u16::from(a) * u16::from(p[3]) + 127) / 255) as u8,
        ];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn network_argb_reaches_the_renderer_with_straight_alpha() {
        let source = TrayIcon::Pixmap {
            width: 1,
            height: 1,
            argb: [128, 255, 64, 16].into(),
        };
        let image = load_icon(&[source], Icon::Executable, 1, [0; 4]).unwrap();
        assert_eq!(image.as_raw()[..], [255, 64, 16, 128]);
    }

    #[test]
    fn unresolved_attention_tries_normal_name_then_normal_pixmap() {
        let root = glib::mkdtemp(std::env::temp_dir().join("mithshell-tray-icon-XXXXXX")).unwrap();
        let path = root.join("normal.png");
        RgbaImage::from_pixel(1, 1, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();
        let sources = [
            TrayIcon::Name(root.join("missing.svg").to_str().unwrap().into()),
            TrayIcon::Sources {
                name: path.to_str().unwrap().into(),
                theme_path: None,
                pixmaps: vec![crate::state::TrayPixmap {
                    width: 1,
                    height: 1,
                    argb: [255, 40, 50, 60].into(),
                }],
            },
        ];
        let load = || load_icon(&sources, Icon::Executable, 1, [0; 4]).unwrap();
        assert_eq!(load().as_raw()[..], [10, 20, 30, 255]);
        fs::remove_file(path).unwrap();
        assert_eq!(load().as_raw()[..], [40, 50, 60, 255]);
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn icon_theme_inheritance_size_scale_and_symbolic_palette() {
        let root = glib::mkdtemp(std::env::temp_dir().join("mithshell-icon-test-XXXXXX")).unwrap();
        let base = root.join("base");
        let child = root.join("child");
        fs::create_dir_all(base.join("16x16/apps")).unwrap();
        fs::create_dir_all(base.join("16x16@2/apps")).unwrap();
        fs::create_dir(&child).unwrap();
        fs::write(child.join("index.theme"), "[Icon Theme]\nInherits=base\n").unwrap();
        // Cycles are legal input to the lookup even when an icon is missing.
        fs::write(
            base.join("index.theme"),
            "\
[Icon Theme]\nDirectories=16x16/apps\nScaledDirectories=16x16@2/apps\nInherits=child\n\
[16x16/apps]\nSize=16\nType=Fixed\n[16x16@2/apps]\nSize=16\nScale=2\nType=Fixed\n",
        )
        .unwrap();
        let small = base.join("16x16/apps/my-app-symbolic.svg");
        let large = base.join("16x16@2/apps/my-app-symbolic.svg");
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red" opacity=".5"/></svg>"#;
        fs::write(&small, svg).unwrap();
        fs::write(&large, svg).unwrap();
        let theme = Theme {
            name: "child".into(),
            roots: vec![root.clone()],
            pixmaps: vec![],
        };
        let lookup = |name, hint, size| theme.lookup(name, hint, size).map(|(p, _)| p);
        assert_eq!(lookup("my-app-symbolic", None, 16), Some(small));
        assert_eq!(lookup("my-app-symbolic", None, 32), Some(large.clone()));
        assert!(theme.lookup("../child", None, 32).is_none());
        assert!(theme.lookup("missing", None, 32).is_none());
        assert!(
            decode_file(
                &large,
                open_regular(&large).unwrap(),
                MAX_RENDER_SIDE + 1,
                [0; 4]
            )
            .is_none()
        );
        let image =
            decode_file(&large, open_regular(&large).unwrap(), 24, [10, 20, 30, 128]).unwrap();
        assert_eq!(image.dimensions(), (24, 24));
        assert_eq!(image.get_pixel(0, 0).0, [10, 20, 30, 64]);
        let path = root.join("full-color.png");
        RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 60, 128]))
            .save(&path)
            .unwrap();
        assert_eq!(
            lookup("full-color", Some(root.as_path()), 24),
            Some(path.clone())
        );
        let image = decode_file(&path, open_regular(&path).unwrap(), 2, [0; 4]).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [10, 20, 60, 128]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn evicting_old_images_keeps_the_recent_ones() {
        let mut cache = Cache::default();
        for key in 0..=MAX_CACHED as u64 {
            cache.get(key, |_| {});
            cache.get(0, |_| panic!("the image in use stays cached"));
        }
        assert!(cache.images.len() <= MAX_CACHED);
        assert!(cache.images.contains_key(&(MAX_CACHED as u64)));
    }
}
