use std::{
    fs::File,
    io::{Cursor, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::LazyLock,
    time::Duration,
};

use image::{DynamicImage, ImageDecoder, ImageReader, RgbaImage};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) fn square_thumbnail(image: DynamicImage, size: u32) -> RgbaImage {
    let edge = image.width().min(image.height());
    image
        .crop_imm(
            (image.width() - edge) / 2,
            (image.height() - edge) / 2,
            edge,
            edge,
        )
        .thumbnail(size, size)
        .to_rgba8()
}

fn read_limited(reader: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_BYTES).then_some(bytes)
}

fn read_file(path: &Path) -> Option<Vec<u8>> {
    // Do not block the loader on a player-supplied FIFO or device.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    read_limited(file)
}

fn decode(bytes: &[u8], size: u32) -> Option<RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > 16 * 1024 * 1024 || decoder.total_bytes() > 96 * 1024 * 1024 {
        return None;
    }
    Some(square_thumbnail(
        DynamicImage::from_decoder(decoder).ok()?,
        size,
    ))
}

pub(crate) fn load_cover(url: &str, size: u32) -> Option<RgbaImage> {
    let bytes = if url.starts_with("file://") {
        let (path, host) = glib::filename_from_uri(url).ok()?;
        if host.is_some_and(|host| !host.eq_ignore_ascii_case("localhost")) {
            return None;
        }
        read_file(&path)?
    } else if url.starts_with("https://") {
        static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
            ureq::Agent::config_builder()
                .https_only(true)
                .timeout_global(Some(Duration::from_secs(6)))
                .build()
                .into()
        });
        read_limited(AGENT.get(url).call().ok()?.body_mut().as_reader())?
    } else {
        return None;
    };
    decode(&bytes, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_cover_is_center_cropped_and_decoded_even_with_an_escaped_path() {
        let (fd, path) = glib::file_open_tmp(Some("mithshell cover-XXXXXX")).unwrap();
        let center = image::Rgba([16, 91, 132, 255]);
        DynamicImage::ImageRgba8(RgbaImage::from_fn(8, 4, |x, _| {
            if (2..6).contains(&x) {
                center
            } else {
                image::Rgba([255; 4])
            }
        }))
        .write_to(&mut File::from(fd), image::ImageFormat::Png)
        .unwrap();
        let uri = glib::filename_to_uri(&path, None).unwrap();
        let pixels = load_cover(&uri, 2);
        std::fs::remove_file(path).unwrap();
        assert!(uri.contains("%20"));
        assert_eq!(pixels, Some(RgbaImage::from_pixel(2, 2, center)));
    }

    #[test]
    fn rejects_nonlocal_uris_http_and_excessive_transfers() {
        assert!(load_cover("file://other.example/etc/passwd", 32).is_none());
        assert!(load_cover("http://localhost/art", 32).is_none());
        assert!(read_limited(std::io::repeat(0)).is_none());
        assert!(decode(b"not an image", 32).is_none());
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(8193, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        assert!(
            decode(encoded.get_ref(), 32).is_none(),
            "reject oversized dimensions before decoding"
        );
    }
}
