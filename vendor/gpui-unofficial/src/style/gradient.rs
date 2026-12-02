// Mithshell's CSS gradient fill for the existing native background paint stage.
use crate::{PlatformAtlas, RenderImage, RenderImageParams, Rgba, Scene};
use image::{Frame, RgbaImage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// CSS background image supported by the native style painter.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum BackgroundGradient {
    /// No image; the solid background is still painted.
    #[default]
    None,
    /// A linear gradient.
    Linear(Arc<LinearBackground>),
}

/// A CSS angle or a direction toward a corner, whose angle depends on layout.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum GradientDirection {
    /// Clockwise from up.
    Degrees(f32),
    /// Horizontal and vertical signs, each -1 or 1.
    Corner(i8, i8),
}

/// Position along the gradient line.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum GradientPosition {
    /// Fraction of the line's length.
    Fraction(f32),
    /// Logical pixels from the beginning of the line.
    Pixels(f32),
}

/// A color and its optional position along the line.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GradientStop {
    /// Stop color, in sRGB.
    pub color: Rgba,
    /// Omitted positions are evenly spaced between specified stops.
    pub position: Option<GradientPosition>,
}

/// The CSS image before layout resolves its direction and stop positions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LinearBackground {
    /// Direction of increasing stop position.
    pub direction: GradientDirection,
    /// Stops in stylesheet order.
    pub stops: Vec<GradientStop>,
}

impl LinearBackground {
    fn axis(&self, width: u32, height: u32) -> (f32, f32) {
        let (x, y) = match self.direction {
            GradientDirection::Degrees(0.) => (0., -1.),
            GradientDirection::Degrees(90.) => (1., 0.),
            GradientDirection::Degrees(180.) => (0., 1.),
            GradientDirection::Degrees(270.) => (-1., 0.),
            GradientDirection::Degrees(angle) => {
                let (sin, cos) = angle.to_radians().sin_cos();
                (sin, -cos)
            }
            GradientDirection::Corner(x, y) => (x as f32 * height as f32, y as f32 * width as f32),
        };
        let norm = x.hypot(y);
        (x / norm, y / norm)
    }

    fn resolved_stops(&self, line: f64, scale: f64) -> Vec<(f64, [f32; 4])> {
        let last = self.stops.len() - 1;
        let mut previous = f64::NEG_INFINITY;
        let mut stops: Vec<_> = self
            .stops
            .iter()
            .enumerate()
            .map(|(i, stop)| {
                let position = match stop.position {
                    Some(GradientPosition::Fraction(p)) => f64::from(p) * line,
                    Some(GradientPosition::Pixels(p)) => f64::from(p) * scale,
                    None if i == 0 => 0.,
                    None if i == last => line,
                    None => f64::NAN,
                };
                let position = if position.is_nan() {
                    position
                } else {
                    previous = position.max(previous);
                    previous
                };
                let Rgba { r, g, b, a } = stop.color;
                // Interpolate premultiplied color; the sprite takes straight BGRA.
                (position, [b * a, g * a, r * a, a])
            })
            .collect();
        let mut start = 0;
        for end in 1..stops.len() {
            if stops[end].0.is_nan() {
                continue;
            }
            let step = (stops[end].0 - stops[start].0) / (end - start) as f64;
            for i in start + 1..end {
                stops[i].0 = stops[start].0 + step * (i - start) as f64;
            }
            start = end;
        }
        stops
    }

    fn raster(&self, key: Geometry, size: (u32, u32), axis: (f32, f32)) -> RgbaImage {
        let (x, y) = axis;
        let (width, height) = (key.width as f32, key.height as f32);
        // The first and last points of the CSS line are projections of opposite corners.
        let line = f64::from(x.abs()) * f64::from(width) + f64::from(y.abs()) * f64::from(height);
        let stops = self.resolved_stops(line, f64::from(key.scale));
        RgbaImage::from_fn(size.0, size.1, |col, row| {
            let cx = ((col as f32 + 0.5) / size.0 as f32 - 0.5) * width;
            let cy = ((row as f32 + 0.5) / size.1 as f32 - 0.5) * height;
            let distance = line / 2. + f64::from(x * cx) + f64::from(y * cy);
            let next = stops.partition_point(|stop| stop.0 <= distance);
            let [mut b, mut g, mut r, mut a] = if next == 0 {
                stops[0].1
            } else if next == stops.len() {
                stops[next - 1].1
            } else {
                let (lower, from) = stops[next - 1];
                let (upper, to) = stops[next];
                let fraction = ((distance - lower) / (upper - lower)) as f32;
                std::array::from_fn(|i| from[i] + fraction * (to[i] - from[i]))
            };
            if let Some(under) = key.under {
                let alpha = under.a * (1. - a);
                b += under.b * alpha;
                g += under.g * alpha;
                r += under.r * alpha;
                a += alpha;
            }
            let byte = |v: f32| (v * 255.).round() as u8;
            if a <= 0. {
                image::Rgba([0; 4])
            } else {
                image::Rgba([byte(b / a), byte(g / a), byte(r / a), byte(a)])
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Geometry {
    width: u32,
    height: u32,
    scale: f32,
    under: Option<Rgba>,
}

struct Cached {
    gradient: Arc<LinearBackground>,
    geometry: Geometry,
    image: Arc<RenderImage>,
    pixels: u64,
}

#[derive(Default)]
pub(crate) struct GradientImages(Vec<Cached>);

impl GradientImages {
    pub(crate) fn get(
        &mut self,
        gradient: &Arc<LinearBackground>,
        mut width: u32,
        mut height: u32,
        scale: f32,
        under: Option<Rgba>,
    ) -> Option<Arc<RenderImage>> {
        if width == 0 || height == 0 || !(2..=64).contains(&gradient.stops.len()) {
            return None;
        }
        let axis = gradient.axis(width, height);
        if !axis.0.is_finite() || !axis.1.is_finite() {
            return None;
        }
        if axis.0 == 0. {
            width = 1;
        }
        if axis.1 == 0. {
            height = 1;
        }
        let geometry = Geometry {
            width,
            height,
            scale,
            under,
        };
        if let Some(entry) = self.0.iter().find(|entry| {
            entry.geometry == geometry
                && (Arc::ptr_eq(&entry.gradient, gradient) || entry.gradient == *gradient)
        }) {
            return Some(entry.image.clone());
        }

        // Keep oversized fills usable while capping upload size and atlas use.
        let area = f64::from(width) * f64::from(height);
        let ratio = (1_048_576. / area)
            .sqrt()
            .min(2048. / f64::from(width.max(height)))
            .min(1.);
        let extent = |n| (f64::from(n) * ratio).floor().max(1.) as u32;
        let size = (extent(width), extent(height));
        let pixels = u64::from(size.0) * u64::from(size.1);
        if self.0.len() >= 64
            || self.0.iter().map(|entry| entry.pixels).sum::<u64>() + pixels > 4_194_304
        {
            return None;
        }
        let image = Arc::new(RenderImage::new([Frame::new(
            gradient.raster(geometry, size, axis),
        )]));
        self.0.push(Cached {
            gradient: gradient.clone(),
            geometry,
            image: image.clone(),
            pixels,
        });
        Some(image)
    }

    pub(crate) fn retain_painted(&mut self, atlas: &dyn PlatformAtlas, scene: &Scene) {
        self.0.retain(|entry| {
            let key: crate::AtlasKey = RenderImageParams {
                image_id: entry.image.id,
                frame_index: 0,
            }
            .into();
            let tile = atlas
                .get_or_insert_with(key.clone(), &mut || Ok(None))
                .ok()
                .flatten();
            // Replayed views still use their original tiles. Retire only after
            // the new scene is complete and no longer contains that tile.
            let live = tile.is_some_and(|tile| {
                scene
                    .polychrome_sprites
                    .iter()
                    .any(|sprite| sprite.tile == tile)
            });
            if !live {
                atlas.remove(&key);
            }
            live
        });
    }
}
