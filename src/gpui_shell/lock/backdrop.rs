use std::{
    collections::HashMap,
    os::unix::fs::FileExt,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    App, PlatformDisplay, RenderImage,
    session_lock::{CaptureFrame, Event},
};
use image::{Frame, RgbaImage, imageops};

use crate::config::LockConfig;

pub(super) const CAPTURE_BUDGET: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct Backdrops(HashMap<u64, Backdrop>);

pub(super) struct Backdrop {
    pub sharp: Arc<RenderImage>,
    pub blurred: Option<Arc<RenderImage>>,
    pub dim: f32,
}

impl Backdrops {
    pub(super) fn get(&self, output: Option<u64>) -> Option<&Backdrop> {
        self.0.get(&output?)
    }

    pub(super) fn take_for_surfaces(&mut self, event: Event) -> Self {
        match event {
            Event::ReadyForSurfaces => std::mem::take(self),
            Event::Denied | Event::Lost | Event::Released => {
                self.0.clear();
                Self::default()
            }
            Event::Locked => Self::default(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn retain_live(
        &mut self,
        displays: &[std::rc::Rc<dyn PlatformDisplay>],
        cx: &mut App,
    ) {
        self.0.retain(|id, backdrop| {
            let live = displays
                .iter()
                .any(|d| d.lock_capture_output() == Some(*id));
            if !live {
                backdrop.evict(cx);
            }
            live
        });
    }

    pub(super) fn clear(&mut self, cx: &mut App) {
        for (_, backdrop) in self.0.drain() {
            backdrop.evict(cx);
        }
    }
}

impl Backdrop {
    fn evict(&self, cx: &mut App) {
        cx.drop_image(self.sharp.clone(), None);
        if let Some(blurred) = &self.blurred {
            cx.drop_image(blurred.clone(), None);
        }
    }
}
pub(super) fn before_deadline<T: Default>(value: T, now: Instant, deadline: Instant) -> T {
    if now < deadline { value } else { T::default() }
}

pub(super) async fn prepare(
    rx: async_channel::Receiver<Vec<CaptureFrame>>,
    settings: LockConfig,
    executor: gpui::BackgroundExecutor,
    deadline: Instant,
) -> Backdrops {
    let decode = async {
        let Ok(frames) = rx.recv().await else {
            return Backdrops::default();
        };
        let images = futures_util::future::join_all(frames.into_iter().map(|frame| {
            let settings = settings.clone();
            executor.spawn(async move {
                let id = frame.output;
                let image =
                    (Instant::now() < deadline).then(|| decode_frame(frame, &settings))??;
                Some((id, image))
            })
        }))
        .await;
        Backdrops(images.into_iter().flatten().collect())
    };
    let timer = executor.timer(deadline.saturating_duration_since(Instant::now()));
    use futures_util::future::{Either, select};
    match select(Box::pin(decode), timer).await {
        Either::Left((images, _)) => before_deadline(images, Instant::now(), deadline),
        Either::Right(_) => Backdrops::default(),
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
    let mut image = RgbaImage::from_raw(frame.width, frame.height, bytes)?;
    // The workspace renderer clears to transparent when it cannot render the desktop.
    if image.pixels().all(|pixel| pixel.0[3] == 0) {
        return None;
    }
    // ARGB8888 on a little-endian host already matches GPUI's BGRA atlas.
    for pixel in image.pixels_mut() {
        pixel.0[3] = 255;
    }
    let as_texture = |pixels| Arc::new(RenderImage::new([Frame::new(pixels)]));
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

    #[test]
    fn late_capture_cannot_delay_or_supply_the_lock() {
        let start = Instant::now();
        let deadline = start + CAPTURE_BUDGET;
        assert_eq!(before_deadline(Some(1), start, deadline), Some(1));
        assert_eq!(before_deadline(Some(1), deadline, deadline), None);
    }

    fn captured(output: u64) -> Backdrops {
        Backdrops(HashMap::from([(
            output,
            Backdrop {
                sharp: Arc::new(RenderImage::new([Frame::new(RgbaImage::new(1, 1))])),
                blurred: None,
                dim: 0.2,
            },
        )]))
    }

    #[test]
    fn denied_lock_drops_pending_images_without_handing_them_to_a_surface() {
        let mut pending = captured(1);
        let image = Arc::downgrade(&pending.0[&1].sharp);
        assert_eq!(pending.take_for_surfaces(Event::Denied).len(), 0);
        assert!(image.upgrade().is_none());
        assert_eq!(pending.take_for_surfaces(Event::ReadyForSurfaces).len(), 0);
    }

    #[test]
    fn reused_proxy_id_does_not_get_another_outputs_capture() {
        let captured = captured(1);
        assert!(captured.get(Some(1)).is_some());
        assert!(captured.get(Some(2)).is_none());
        assert!(captured.get(None).is_none());
    }
}
