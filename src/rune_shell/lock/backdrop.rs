use std::{
    collections::HashMap,
    os::unix::fs::FileExt,
    time::{Duration, Instant},
};

use image::{RgbaImage, imageops};
use rune::{Display, DisplayId, Pixels};

use super::capture::CaptureFrame;
use crate::{config::LockConfig, rune_shell::ui};

pub(super) const CAPTURE_BUDGET: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct Backdrops(HashMap<DisplayId, Backdrop>);

pub(super) struct Backdrop {
    pub sharp: Pixels,
    pub blurred: Option<Pixels>,
    pub dim: f32,
}

impl Backdrops {
    pub(super) fn get(&self, output: &DisplayId) -> Option<&Backdrop> {
        self.0.get(output)
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn retain_live(&mut self, displays: &[Display]) {
        self.0
            .retain(|id, _| displays.iter().any(|d| d.id.as_ref() == Some(id)));
    }

    /// The pixels go with the last surface that shows them.
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

pub(super) fn before_deadline<T: Default>(value: T, now: Instant, deadline: Instant) -> T {
    if now < deadline { value } else { T::default() }
}

pub(super) async fn prepare(
    rx: async_channel::Receiver<Vec<CaptureFrame>>,
    settings: LockConfig,
    deadline: Instant,
) -> Backdrops {
    let decode = async {
        let Ok(frames) = rx.recv().await else {
            return Backdrops::default();
        };
        let images = futures_util::future::join_all(frames.into_iter().map(|frame| {
            let settings = settings.clone();
            ui::background(move || {
                let id = frame.output.clone();
                let image =
                    (Instant::now() < deadline).then(|| decode_frame(frame, &settings))??;
                Some((id, image))
            })
        }))
        .await;
        Backdrops(images.into_iter().flatten().flatten().collect())
    };
    match tokio::time::timeout_at(deadline.into(), decode).await {
        Ok(images) => before_deadline(images, Instant::now(), deadline),
        Err(_) => Backdrops::default(),
    }
}

fn decode_frame(frame: CaptureFrame, settings: &LockConfig) -> Option<Backdrop> {
    if !cfg!(target_endian = "little") {
        return None;
    }
    let width = frame.width as usize;
    let height = frame.height as usize;
    let mut bytes = vec![0; width * height * 4];
    frame.file.read_exact_at(&mut bytes, 0).ok()?;
    drop(frame.file);
    // The workspace renderer clears to transparent when it cannot render the desktop.
    if bytes.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        return None;
    }
    // ARGB8888 on a little-endian host is BGRA in memory; Rune takes RGBA.
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    let image = RgbaImage::from_raw(frame.width, frame.height, bytes)?;
    let as_texture = |image: RgbaImage| {
        let (width, height) = image.dimensions();
        Pixels::from_rgba(width, height, image.into_raw())
    };
    let blurred = (settings.blur_radius != 0).then(|| {
        let factor = settings.blur_downscale.clamp(1, 32);
        let size = |n: u32| (n / factor).max(1);
        let smaller = imageops::resize(
            &image,
            size(frame.width),
            size(frame.height),
            imageops::FilterType::Nearest,
        );
        as_texture(imageops::fast_blur(
            &smaller,
            settings.blur_radius.min(32) as f32,
        ))
    });
    Some(Backdrop {
        sharp: as_texture(image),
        blurred,
        dim: if settings.dim.is_finite() {
            settings.dim.clamp(0., 1.) as f32
        } else {
            0.55
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn late_capture_cannot_delay_or_supply_the_lock() {
        let start = Instant::now();
        let deadline = start + CAPTURE_BUDGET;
        assert_eq!(before_deadline(Some(1), start, deadline), Some(1));
        assert_eq!(before_deadline(Some(1), deadline, deadline), None);
    }

    fn captured(output: u64) -> Backdrops {
        Backdrops(HashMap::from([(
            DisplayId::from_raw(output),
            Backdrop {
                sharp: Pixels::from_rgba(1, 1, vec![0; 4]),
                blurred: None,
                dim: 0.2,
            },
        )]))
    }

    #[test]
    fn denied_lock_drops_its_images() {
        let mut images = captured(1);
        let image = Arc::downgrade(&images.0[&DisplayId::from_raw(1)].sharp.source);
        images.clear();
        assert_eq!(images.len(), 0);
        assert!(image.upgrade().is_none());
    }

    #[test]
    fn unplugged_output_does_not_leave_its_capture_to_another() {
        let mut captured = captured(1);
        assert!(captured.get(&DisplayId::from_raw(1)).is_some());
        assert!(captured.get(&DisplayId::from_raw(2)).is_none());
        captured.retain_live(&[]);
        assert!(captured.get(&DisplayId::from_raw(1)).is_none());
    }

    #[test]
    fn captured_pixels_keep_their_colors_and_a_blank_capture_is_refused() {
        let frame = |bytes: &[u8]| {
            let file = tempfile();
            file.write_all_at(bytes, 0).unwrap();
            CaptureFrame {
                output: DisplayId::from_raw(1),
                width: 1,
                height: 1,
                file,
            }
        };
        let settings = LockConfig {
            blur_radius: 0,
            ..Default::default()
        };
        let backdrop = decode_frame(frame(&[1, 2, 3, 4]), &settings).unwrap();
        assert_eq!(backdrop.sharp.to_rgba(), Some((1, 1, vec![3, 2, 1, 255])));
        assert!(decode_frame(frame(&[1, 2, 3, 0]), &settings).is_none());
    }

    fn tempfile() -> std::fs::File {
        rustix::fs::memfd_create("lock-test", rustix::fs::MemfdFlags::CLOEXEC)
            .unwrap()
            .into()
    }
}
