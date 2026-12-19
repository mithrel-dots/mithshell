//! Chrome glyphs drawn from the outlines of an installed Nerd Font, centred on their ink.

use std::{collections::HashMap, fmt::Write, process::Command, sync::LazyLock};

use image::RgbaImage;
use rune_font::{FontRef, GlyphScratch, OutlineSink};

use super::{Icon, svg};

pub(super) struct Glyph {
    svg: String,
    /// Side of the drawn square, in ems.
    pub extent: f32,
}

impl Glyph {
    pub fn render(&self, side: i32) -> Option<RgbaImage> {
        svg::render(self.svg.as_bytes(), side, Some([255; 4]))
    }
}

static GLYPHS: LazyLock<HashMap<char, Glyph>> =
    LazyLock::new(|| installed_font().unwrap_or_default());

pub(in crate::rune_shell) fn has_glyph(icon: Icon) -> bool {
    GLYPHS.contains_key(&icon.glyph())
}

pub(super) fn outline(icon: Icon) -> Option<&'static Glyph> {
    GLYPHS.get(&icon.glyph())
}

/// The outlines of every chrome glyph in the font that fontconfig finds to cover them.
fn installed_font() -> Option<HashMap<char, Glyph>> {
    let charset = Icon::glyphs()
        .map(|glyph| format!("{:x}", glyph as u32))
        .collect::<Vec<_>>()
        .join(" ");
    let pattern = format!("Symbols Nerd Font,Symbols Nerd Font Mono:charset={charset}");
    let found = Command::new("fc-match")
        .args(["-f", "%{file}\\n%{index}", &pattern])
        .output()
        .ok()?;
    let found = String::from_utf8(found.stdout).ok()?;
    let (file, index) = found.split_once('\n')?;
    let data = std::fs::read(file).ok()?;
    let font = FontRef::from_index(&data, index.parse().ok()?).ok()?;
    let em = f32::from(font.head().ok()?.units_per_em);
    let cmap = font.cmap().ok()?;
    let mut scratch = GlyphScratch::default();
    let glyphs = Icon::glyphs().filter_map(|ch| {
        let mut path = Path::default();
        font.outline_glyph(cmap.map(ch)?, &[], &mut scratch, &mut path)
            .ok()?;
        Some((ch, path.finish(em)?))
    });
    Some(glyphs.collect())
}

/// Collects an SVG path, with y pointing down, and its bounds.
#[derive(Default)]
struct Path {
    data: String,
    bounds: Option<[f32; 4]>,
}

impl Path {
    fn command(&mut self, name: char, points: &[(f32, f32)]) {
        self.data.push(name);
        for &(x, y) in points {
            let _ = write!(self.data, "{x} {} ", -y);
            // Control points bound the curve closely enough: these glyphs have points at extrema.
            let [left, top, right, bottom] = self.bounds.unwrap_or([x, -y, x, -y]);
            self.bounds = Some([left.min(x), top.min(-y), right.max(x), bottom.max(-y)]);
        }
    }

    fn finish(self, em: f32) -> Option<Glyph> {
        let [left, top, right, bottom] = self.bounds?;
        let side = em.max(right - left).max(bottom - top);
        let x = (left + right - side) / 2.;
        let y = (top + bottom - side) / 2.;
        Some(Glyph {
            svg: format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{x} {y} {side} {side}"><path d="{}"/></svg>"#,
                self.data
            ),
            extent: side / em,
        })
    }
}

impl OutlineSink for Path {
    fn move_to(&mut self, x: f32, y: f32) {
        self.command('M', &[(x, y)]);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.command('L', &[(x, y)]);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.command('Q', &[(cx, cy), (x, y)]);
    }

    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        self.command('C', &[(c1x, c1y), (c2x, c2y), (x, y)]);
    }

    fn close(&mut self) {
        self.command('Z', &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glyph_is_centred_on_its_ink_and_wide_ink_overflows_the_em() {
        // A 2000x1000 bar in a font with 1000 units per em.
        let mut path = Path::default();
        path.move_to(100., 0.);
        path.line_to(2100., 0.);
        path.line_to(2100., 1000.);
        path.line_to(100., 1000.);
        path.close();
        let glyph = path.finish(1000.).unwrap();
        assert_eq!(glyph.extent, 2.);
        let image = glyph.render(8).unwrap();
        for (x, y, _) in image.enumerate_pixels() {
            let inked = (2..6).contains(&y);
            assert_eq!(image.get_pixel(x, y)[3] == 255, inked, "{x},{y}");
        }
    }
}
