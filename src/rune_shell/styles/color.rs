//! CSS colors. Shell colors mix in gamma-encoded sRGB, as CSS does; Rune's are linear.

use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in crate::rune_shell) struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

pub(in crate::rune_shell) const fn rgba(hex: u32) -> Rgba {
    let [r, g, b, a] = hex.to_be_bytes();
    Rgba {
        r: r as f32 / 255.,
        g: g as f32 / 255.,
        b: b as f32 / 255.,
        a: a as f32 / 255.,
    }
}

pub(in crate::rune_shell) const fn rgb(hex: u32) -> Rgba {
    rgba(hex << 8 | 0xff)
}

impl Rgba {
    pub const TRANSPARENT: Self = rgba(0);

    /// A palette value. The theme engine only produces valid ones.
    pub fn parse(value: &str) -> Self {
        literal(value).unwrap_or_default()
    }

    pub fn hex_or(value: &str, fallback: Self) -> Self {
        literal(value).unwrap_or(fallback)
    }

    pub fn alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    /// `t` of the way to `other` with premultiplied alpha.
    pub fn mix(self, other: Self, t: f32) -> Self {
        let (from, to) = (self.a * (1. - t), other.a * t);
        let a = from + to;
        if a <= 0. {
            return Self::TRANSPARENT;
        }
        let mix = |x: f32, y: f32| (x * from + y * to) / a;
        Self {
            r: mix(self.r, other.r),
            g: mix(self.g, other.g),
            b: mix(self.b, other.b),
            a,
        }
    }

    pub fn bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a].map(|c| (c * 255.).round() as u8)
    }

    pub(super) fn hex(self) -> String {
        let [r, g, b, a] = self.bytes();
        if self.a == 1. {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        }
    }

    /// Scale HSL saturation and lightness, as GTK's `shade()`.
    fn shade(self, factor: f32) -> Self {
        let max = self.r.max(self.g).max(self.b);
        let min = self.r.min(self.g).min(self.b);
        let (lightness, range) = ((max + min) / 2., max - min);
        if range == 0. {
            let grey = (lightness * factor).clamp(0., 1.);
            return Self {
                r: grey,
                g: grey,
                b: grey,
                a: self.a,
            };
        }
        let hue = 60.
            * if max == self.r {
                ((self.g - self.b) / range).rem_euclid(6.)
            } else if max == self.g {
                (self.b - self.r) / range + 2.
            } else {
                (self.r - self.g) / range + 4.
            };
        let saturation = range / (1. - (2. * lightness - 1.).abs());
        let (s, l) = (
            (saturation * factor).clamp(0., 1.),
            (lightness * factor).clamp(0., 1.),
        );
        let channel = |n: f32| {
            let k = (n + hue / 30.).rem_euclid(12.);
            l - s * l.min(1. - l) * (k - 3.).min(9. - k).clamp(-1., 1.)
        };
        Self {
            r: channel(0.),
            g: channel(8.),
            b: channel(4.),
            a: self.a,
        }
    }
}

impl From<Rgba> for rune::Color {
    fn from(c: Rgba) -> Self {
        let linear = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        Self {
            r: linear(c.r),
            g: linear(c.g),
            b: linear(c.b),
            a: c.a,
        }
    }
}

fn literal(value: &str) -> Option<Rgba> {
    let c: svgtypes::Color = value.parse().ok()?;
    Some(rgba(u32::from_be_bytes([c.red, c.green, c.blue, c.alpha])))
}

pub(super) fn parse(value: &str, names: &HashMap<String, String>) -> Option<Rgba> {
    resolve(value, names, 0)
}

fn resolve(value: &str, names: &HashMap<String, String>, depth: u8) -> Option<Rgba> {
    if depth > 16 {
        return None;
    }
    let value = value.trim();
    if let Some(key) = value.strip_prefix('@') {
        return resolve(names.get(key)?, names, depth + 1);
    }
    if value == "transparent" || value == "none" {
        return Some(Rgba::TRANSPARENT);
    }
    if let Some((function, args)) = value.split_once('(')
        && matches!(function, "alpha" | "shade")
    {
        let (base, factor) = args.strip_suffix(')')?.rsplit_once(',')?;
        let base = resolve(base, names, depth + 1)?;
        let factor = finite(factor)?;
        return Some(if function == "alpha" {
            base.alpha(base.a * factor)
        } else {
            base.shade(factor)
        });
    }
    literal(value)
}

pub(super) fn finite(text: &str) -> Option<f32> {
    text.trim().parse::<f32>().ok().filter(|n| n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shade_scales_lightness_and_saturation_of_any_hue() {
        let near = |a: Rgba, b: u32| {
            let b = rgb(b);
            [(a.r, b.r), (a.g, b.g), (a.b, b.b)]
                .iter()
                .all(|(a, b)| (a - b).abs() < 0.006)
        };
        for hex in [0xff0000, 0x336699, 0xc0ffee, 0x808080, 0x123456, 0xfedcba] {
            assert!(near(rgb(hex).shade(1.), hex), "{hex:06x}");
        }
        assert!(near(rgb(0xff0000).shade(0.5), 0x602020));
        assert!(near(rgb(0x808080).shade(0.5), 0x404040));
        assert!(near(rgb(0x808080).shade(3.), 0xffffff));
    }
}
