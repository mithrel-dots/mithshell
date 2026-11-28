use std::{io::Read, sync::Arc};

use flate2::read::GzDecoder;
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use resvg::{tiny_skia, usvg};

const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;

fn icon_options() -> usvg::Options<'static> {
    usvg::Options {
        // Only vector content from the selected file. A missing base directory
        // alone does not disable file resolution in usvg.
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            resolve_data: Box::new(|_, _, _| None),
        },
        ..Default::default()
    }
}

pub(super) fn render(bytes: &[u8], pixels: i32, tint: Option<[u8; 4]>) -> Option<Arc<RenderImage>> {
    if bytes.len() > MAX_SVG_BYTES {
        return None;
    }
    let mut inflated = Vec::new();
    let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        GzDecoder::new(bytes)
            .take(MAX_SVG_BYTES as u64 + 1)
            .read_to_end(&mut inflated)
            .ok()?;
        if inflated.len() > MAX_SVG_BYTES {
            return None;
        }
        inflated.as_slice()
    } else {
        bytes
    };
    let xml = usvg::roxmltree::Document::parse_with_options(
        std::str::from_utf8(bytes).ok()?,
        usvg::roxmltree::ParsingOptions {
            nodes_limit: 16_384,
            ..Default::default() // No DTD or external entity resolver.
        },
    )
    .ok()?;
    if xml
        .descendants()
        .any(|node| node.ancestors().nth(64).is_some())
    {
        return None;
    }
    let tree = usvg::Tree::from_xmltree(&xml, &icon_options()).ok()?;
    let source = tree.size();
    let longest = source.width().max(source.height());
    // Filter layers and pattern tiles can allocate at a size chosen by the
    // document, independently of the requested icon canvas.
    if longest > super::MAX_SOURCE_SIDE as f32
        || tree.root().children().is_empty()
        || !tree.patterns().is_empty()
        || !tree.filters().is_empty()
    {
        return None;
    }
    let scale = pixels as f32 / longest;
    let size = source.scale_by(scale)?.to_int_size();
    let mut pixmap = tiny_skia::Pixmap::new(size.width(), size.height())?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut rgba = RgbaImage::from_raw(size.width(), size.height(), pixmap.take())?;
    if tint.is_some() {
        super::tint_and_swap(&mut rgba, tint);
    } else {
        for p in rgba.pixels_mut() {
            gpui::swap_rgba_pa_to_bgra(&mut p.0);
        }
    }
    Some(Arc::new(RenderImage::new([Frame::new(rgba)])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};

    #[test]
    fn image_resolvers_decline_even_a_known_fixture() {
        let dir = glib::mkdtemp(std::env::temp_dir().join("mithshell-svg-XXXXXX")).unwrap();
        let path = dir.join("fixture.png");
        RgbaImage::new(1, 1).save(&path).unwrap();
        let options = icon_options();
        let resolver = &options.image_href_resolver;
        assert!((resolver.resolve_string)(path.to_str().unwrap(), &options).is_none());
        assert!(
            (resolver.resolve_data)("image/png", Arc::new(fs::read(&path).unwrap()), &options)
                .is_none()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn self_contained_svg_and_svgz_fit_both_axes() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="20"><rect width="10" height="20" fill="red"/></svg>"#;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(svg).unwrap();
        for bytes in [svg.as_slice(), &gzip.finish().unwrap()] {
            let image = render(bytes, 24, None).unwrap();
            assert_eq!(image.size(0), gpui::size(12.into(), 24.into()));
            assert_eq!(&image.as_bytes(0).unwrap()[..4], [0, 0, 255, 255]);
        }
    }
}
