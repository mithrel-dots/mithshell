use image::{DynamicImage, Rgba, RgbaImage};

/// Pass bounded XPM records to the XPM decoder, never arbitrary file bytes
/// to a loader that can sniff and dispatch to a different rasterizer.
pub(super) fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let text = std::str::from_utf8(bytes).ok()?.trim_ascii_start();
    let mut records = text
        .strip_prefix("/* XPM */")?
        .split('"')
        .skip(1)
        .step_by(2);
    let mut fields = records.next()?.split_ascii_whitespace();
    let mut number = || fields.next()?.parse::<usize>().ok();
    let (width, height, colors, cpp) = (number()?, number()?, number()?, number()?);
    if !(1..=1024).contains(&width)
        || !(1..=1024).contains(&height)
        || !(1..=4096).contains(&colors)
        || !(1..=8).contains(&cpp)
    {
        return None;
    }
    let header = format!("{width} {height} {colors} {cpp}");
    let mut rows = vec![header.as_str()];
    for i in 0..colors + height {
        let row = records.next()?;
        if row.contains(['\0', '\r', '\n', '\\'])
            || (i < colors && row.len() <= cpp)
            || (i >= colors && row.len() != width * cpp)
        {
            return None;
        }
        rows.push(row);
    }
    let pixbuf = gdk_pixbuf::Pixbuf::from_xpm_data(&rows).ok()?;
    let mut rgba = RgbaImage::new(width as u32, height as u32);
    let data = pixbuf.read_pixel_bytes();
    for (row, out) in data
        .chunks(pixbuf.rowstride() as usize)
        .zip(rgba.rows_mut())
    {
        for (p, out) in row.chunks_exact(pixbuf.n_channels() as usize).zip(out) {
            *out = Rgba([p[0], p[1], p[2], p.get(3).copied().unwrap_or(255)]);
        }
    }
    Some(DynamicImage::ImageRgba8(rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_ordinary_xpm_records() {
        let xpm = br##"/* XPM */
static const char *icon[] = {"2 1 2 1", "a c #123456", ". c None", "a."};"##;
        let rgba = decode(xpm).unwrap().into_rgba8();
        assert_eq!(rgba.dimensions(), (2, 1));
        assert_eq!(rgba.get_pixel(0, 0).0, [0x12, 0x34, 0x56, 255]);
        assert_eq!(rgba.get_pixel(1, 0).0[3], 0);
    }
}
