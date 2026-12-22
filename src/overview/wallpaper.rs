//! Mirror Skwd's static background without exposing the full-size windows below.
use super::*;
use gdk_pixbuf::Pixbuf;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

fn load(name: &str) -> Result<Pixbuf> {
    let cache = crate::config::xdg_dir("XDG_CACHE_HOME", ".cache")?.join("skwd-wall-v2");
    let outputs: serde_json::Value =
        serde_json::from_reader(File::open(cache.join("outputs.json"))?)?;
    let item = &outputs[name];
    ensure!(
        item["type"] == "static",
        "no static wallpaper on this output"
    );
    let path = item["path"].as_str().context("missing wallpaper path")?;
    Ok(Pixbuf::from_file_at_scale(path, 1920, 1080, true)?)
}

fn crop((bw, bh): (i32, i32), (w, h): (i32, i32)) -> (f64, f64, f64, f64) {
    let scale = (bw as f64 / w as f64).min(bh as f64 / h as f64);
    let width = w as f64 * scale;
    let height = h as f64 * scale;
    (
        (bw as f64 - width).max(0.0) / 2.0,
        (bh as f64 - height).max(0.0) / 2.0,
        width,
        height,
    )
}

pub(super) fn background(
    name: &str,
    shm: &Shm,
    q: &Q,
) -> Result<(wl_buffer::WlBuffer, (i32, i32))> {
    let pixbuf = match load(name) {
        Ok(image) => image,
        Err(err) => {
            log::debug!("overview wallpaper unavailable: {err}");
            let (file, bg) = buffer(shm, q, 1, 1)?;
            file.write_all_at(&[28, 21, 18, 255], 0)?;
            return Ok((bg, (1, 1)));
        }
    };
    let (w, h) = (pixbuf.width(), pixbuf.height());
    let (file, bg) = buffer(shm, q, w as u32, h as u32)?;
    let channels = pixbuf.n_channels() as usize;
    let bytes = pixbuf.read_pixel_bytes();
    let mut line = vec![255; w as usize * 4];
    for (y, row) in bytes.chunks(pixbuf.rowstride() as usize).enumerate() {
        for (src, dst) in row.chunks_exact(channels).zip(line.as_chunks_mut::<4>().0) {
            // Dim the wallpaper slightly and keep the backdrop opaque.
            let dim = |c: u8| (u16::from(c) * 3 / 4) as u8;
            dst[..3].copy_from_slice(&[dim(src[2]), dim(src[1]), dim(src[0])]);
        }
        file.write_all_at(&line, (y * line.len()) as u64)?;
    }
    Ok((bg, (w, h)))
}

pub(super) fn fill(view: &WpViewport, image: (i32, i32), output: (i32, i32)) {
    let (x, y, w, h) = crop(image, output);
    view.set_source(x, y, w, h);
    view.set_destination(output.0, output.1);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fill_crops_the_correct_axis() {
        assert_eq!(crop((1920, 810), (3840, 2160)), (240., 0., 1440., 810.));
        assert_eq!(crop((1920, 810), (5120, 1440)), (0., 135., 1920., 540.));
    }
    #[test]
    #[ignore = "requires a running Skwd session and a static image"]
    fn current_output_wallpaper() -> Result<()> {
        let monitors: Vec<Monitor> = query_json("monitors")?;
        let conn = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<State>(&conn)?;
        let q = &queue.handle();
        let shm: Shm = globals.bind(q, 1..=1, ())?;
        for m in monitors {
            let start = Instant::now();
            let (bg, (w, h)) = background(&m.name, &shm, q)?;
            ensure!(w > 1 && h > 1, "wallpaper fallback");
            eprintln!("{} wallpaper {}x{} {:.1?}", m.name, w, h, start.elapsed());
            bg.destroy();
        }
        Ok(())
    }
}
