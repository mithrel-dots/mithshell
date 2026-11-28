//! Native shell chrome and foreign icons. Decode on a worker; keep the GPU
//! image only while its element is mounted, including during size/palette changes.
mod svg;
mod theme;
mod xpm;

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Cursor, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
};

use gpui::{
    App, Global, IntoElement, ObjectFit, Pixels, RenderImage, RenderOnce, Rgba, Role, SharedString,
    StyledImage, Task, Window, div, font, img, prelude::*, px,
};
use image::{DynamicImage, Frame, ImageFormat, ImageReader, RgbaImage};

pub(crate) use crate::icon::Icon;
use crate::{
    config::IconStyle,
    state::{TrayIcon, TrayItem},
};
use theme::Theme;

const MAX_RENDER_SIDE: i32 = 1024;
const MAX_SOURCE_SIDE: u32 = 8192;

pub(super) fn foreign(name: Option<&str>, fallback: Icon, size: Pixels, color: Rgba) -> NativeIcon {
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

pub(super) fn tray(item: &TrayItem, size: Pixels, color: Rgba) -> NativeIcon {
    NativeIcon {
        sources: item.icon_choices().cloned().collect(),
        revision: item.icon_revision,
        fallback: Icon::Executable,
        glyph: false,
        circle: None,
        size,
        color,
    }
}

pub(super) fn chrome(icon: Icon, style: IconStyle, size: Pixels, color: Rgba) -> NativeIcon {
    NativeIcon {
        glyph: style == IconStyle::Glyph,
        ..foreign(None, icon, size, color)
    }
}

#[derive(IntoElement)]
pub(super) struct NativeIcon {
    sources: Vec<TrayIcon>,
    revision: u64,
    fallback: Icon,
    glyph: bool,
    circle: Option<Pixels>,
    size: Pixels,
    color: Rgba,
}

impl NativeIcon {
    /// Resize and crop the image at paint time without reloading it at each animation step.
    pub(super) fn in_circle(mut self, diameter: Pixels) -> Self {
        self.circle = Some(diameter);
        self
    }
}

#[derive(Default)]
struct GlyphFonts(HashMap<char, Option<SharedString>>);
impl Global for GlyphFonts {}

/// Finding a glyph's font loads installed families until one has it. Pay for that
/// before the first frame, as GTK's coverage probe does, not when an icon first appears.
pub(super) fn warm_glyph_fonts(cx: &mut App) {
    for glyph in Icon::glyphs() {
        glyph_font(glyph, cx);
    }
}

pub(super) fn glyph_font(ch: char, cx: &mut App) -> Option<SharedString> {
    if let Some(family) = cx.default_global::<GlyphFonts>().0.get(&ch) {
        return family.clone();
    }
    let text = cx.text_system();
    let names = text.all_font_names();
    let family = ["Symbols Nerd Font", "Symbols Nerd Font Mono"]
        .into_iter()
        .chain(names.iter().map(String::as_str))
        .find(|name| {
            let face = text.resolve_font(&font(name.to_string()));
            text.typographic_bounds(face, px(16.), ch)
                .is_ok_and(|b| b.size.width > px(0.))
        })
        .map(|s| SharedString::from(s.to_owned()));
    cx.global_mut::<GlyphFonts>().0.insert(ch, family.clone());
    family
}

/// Icon fonts often advertise an advance narrower than the ink (or wider), which
/// off-centres the glyph in a centred box. Offset by the ink's distance from the advance centre.
fn glyph_shift(family: &str, ch: char, size: Pixels, cx: &mut App) -> Pixels {
    let key = (family.to_owned(), ch, f32::from(size).to_bits());
    if let Some(shift) = cx.default_global::<GlyphShifts>().0.get(&key) {
        return *shift;
    }
    let text = cx.text_system();
    let measure = || {
        let face = text.resolve_font(&font(family.to_owned()));
        let ink = text.typographic_bounds(face, size, ch).ok()?;
        let advance = text.advance(face, size, ch).ok()?.width;
        Some(advance / 2. - (ink.origin.x + ink.size.width / 2.))
    };
    let shift = measure().unwrap_or_default();
    cx.default_global::<GlyphShifts>().0.insert(key, shift);
    shift
}

#[derive(Default)]
struct GlyphShifts(HashMap<(String, char, u32), Pixels>);
impl Global for GlyphShifts {}

struct Loaded {
    image: Option<Arc<RenderImage>>,
    _task: Task<()>,
}

impl RenderOnce for NativeIcon {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let icon = self.fallback;
        let size = self.circle.unwrap_or(self.size);
        let frame = div()
            .id("icon-image")
            .role(Role::Image)
            .aria_label(icon.label())
            .flex_none()
            .size(size)
            .flex()
            .items_center()
            .justify_center()
            .text_size(size)
            .line_height(size)
            .text_color(self.color);
        if self.glyph
            && let Some(family) = glyph_font(icon.glyph(), cx)
        {
            let shift = glyph_shift(&family, icon.glyph(), size, cx);
            return frame
                .font_family(family)
                .child(div().relative().left(shift).child(icon.glyph().to_string()));
        }
        let pixels = (f32::from(self.size) * window.scale_factor())
            .round()
            .clamp(1., MAX_RENDER_SIDE as f32) as i32;
        let tint = [self.color.r, self.color.g, self.color.b, self.color.a]
            .map(|component| (component * 255.).round() as u8);
        // Keyed element state evicts the previous revision when it leaves the frame.
        let id = gpui::hash(&(&self.sources, self.revision, icon, pixels, tint));
        let loaded = window.use_keyed_state(("native-icon", id), cx, move |_, cx| {
            let decode = cx
                .background_executor()
                .spawn(async move { load_icon(&self.sources, icon, pixels, tint) });
            let task = cx.spawn(async move |this, cx| {
                let image = decode.await;
                let _ = this.update(cx, |loaded: &mut Loaded, cx| {
                    loaded.image = image;
                    cx.notify();
                });
            });
            cx.on_release(|loaded: &mut Loaded, cx| {
                if let Some(image) = loaded.image.take() {
                    cx.drop_image(image, None);
                }
            })
            .detach();
            Loaded {
                image: None,
                _task: task,
            }
        });
        if let Some(image) = &loaded.read(cx).image {
            frame.child(
                img(image.clone())
                    .size_full()
                    .when(self.circle.is_some(), |image| {
                        image.object_fit(ObjectFit::Cover).rounded_full()
                    }),
            )
        } else {
            frame.child("◇")
        }
    }
}

fn load_icon(
    sources: &[TrayIcon],
    fallback: Icon,
    pixels: i32,
    tint: [u8; 4],
) -> Option<Arc<RenderImage>> {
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

fn decode_file(path: &Path, file: File, pixels: i32, tint: [u8; 4]) -> Option<Arc<RenderImage>> {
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

fn raster(image: DynamicImage, side: i32, tint: Option<[u8; 4]>) -> Arc<RenderImage> {
    let mut rgba = image.thumbnail(side as u32, side as u32).into_rgba8();
    tint_and_swap(&mut rgba, tint);
    Arc::new(RenderImage::new([Frame::new(rgba)]))
}

fn tint_and_swap(image: &mut RgbaImage, tint: Option<[u8; 4]>) {
    for p in image.pixels_mut() {
        if let Some([r, g, b, a]) = tint {
            p.0 = [
                b,
                g,
                r,
                ((u16::from(a) * u16::from(p[3]) + 127) / 255) as u8,
            ];
        } else {
            p.0.swap(0, 2); // GPUI RenderImage stores BGRA.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{DevicePixels, size};
    use std::fs;

    #[test]
    fn network_argb_reaches_the_renderer_with_straight_alpha() {
        let source = TrayIcon::Pixmap {
            width: 1,
            height: 1,
            argb: [128, 255, 64, 16].into(),
        };
        let image = load_icon(&[source], Icon::Executable, 1, [0; 4]).unwrap();
        assert_eq!(image.as_bytes(0).unwrap(), [16, 64, 255, 128]);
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
        assert_eq!(load().as_bytes(0).unwrap(), [30, 20, 10, 255]);
        fs::remove_file(path).unwrap();
        assert_eq!(load().as_bytes(0).unwrap(), [60, 50, 40, 255]);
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
        assert_eq!(
            image.size(0),
            size(DevicePixels::from(24), DevicePixels::from(24))
        );
        assert_eq!(&image.as_bytes(0).unwrap()[..4], [30, 20, 10, 64]);
        let path = root.join("full-color.png");
        RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 60, 128]))
            .save(&path)
            .unwrap();
        assert_eq!(
            lookup("full-color", Some(root.as_path()), 24),
            Some(path.clone())
        );
        let image = decode_file(&path, open_regular(&path).unwrap(), 2, [0; 4]).unwrap();
        assert_eq!(&image.as_bytes(0).unwrap()[..4], [60, 20, 10, 128]);
        fs::remove_dir_all(root).unwrap();
    }
}
