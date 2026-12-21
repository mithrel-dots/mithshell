//! Geometry, colors and controls shared by the shell's surfaces.

use anyhow::Result;
use rune::El;

use super::{
    action_permit,
    styles::{self, Rgba, rgb},
    ui,
};
use crate::{state::Palette, tarragon::ActionPermit};

/// Logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Size {
    pub width: f32,
    pub height: f32,
}

pub(super) const fn size(width: f32, height: f32) -> Size {
    Size { width, height }
}

impl From<(f32, f32)> for Size {
    fn from((width, height): (f32, f32)) -> Self {
        size(width, height)
    }
}

impl From<Size> for (f32, f32) {
    fn from(size: Size) -> Self {
        (size.width, size.height)
    }
}

/// Logical pixels, in the coordinates of its surface or output.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub(super) const fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }

    pub fn size(&self) -> Size {
        size(self.width, self.height)
    }

    /// `el` at this place in its parent, out of the flow.
    pub fn place(&self, el: El) -> El {
        el.absolute(self.x, self.y).size(self.width, self.height)
    }
}

/// Wayland has integer input rectangles: cover a rounded box with strips and leave its
/// transparent corners to the windows below.
pub(super) fn rounded_region(bounds: Rect, top: f32, bottom: f32, region: &mut Vec<Rect>) {
    let width = bounds.width.round() as i32;
    let height = bounds.height.round() as i32;
    let radius = |r: f32| (r.round() as i32).clamp(0, width.min(height) / 2);
    let (top, bottom) = (radius(top), radius(bottom));
    let mut strip = |inset: i32, y: i32, h: i32| {
        if h > 0 {
            region.push(rect(
                bounds.x + inset as f32,
                bounds.y + y as f32,
                (width - 2 * inset) as f32,
                h as f32,
            ));
        }
    };
    strip(0, top, height - top - bottom);
    for (r, reverse) in [(top, false), (bottom, true)] {
        let radius = r as f32;
        for y in 0..r {
            let dy = radius - y as f32 - 0.5;
            let inset = (radius - (radius * radius - dy * dy).sqrt()).round() as i32;
            strip(inset, if reverse { height - 1 - y } else { y }, 1);
        }
    }
}

/// Elements that make the surface take the pointer over `region`. Put them behind the content.
pub(super) fn input(region: &[Rect]) -> impl Iterator<Item = El> + '_ {
    region
        .iter()
        .map(|rect| rect.place(rune::el()).hit().a11y_hidden())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Colors {
    pub surface: Rgba,
    pub card: Rgba,
    pub raised: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub outline: Rgba,
    pub primary: Rgba,
    pub on_primary: Rgba,
    pub tertiary: Rgba,
    pub error: Rgba,
}

impl From<&Palette> for Colors {
    fn from(p: &Palette) -> Self {
        let color = |value: &str, fallback| Rgba::hex_or(value, rgb(fallback));
        Self {
            surface: color(&p.surface, 0x141318),
            card: color(&p.surface_container_low, 0x1d1b20),
            raised: color(&p.surface_container_high, 0x2b2930),
            text: color(&p.on_surface, 0xe6e0e9),
            muted: color(&p.on_surface_variant, 0xcac4d0),
            outline: color(&p.outline_variant, 0x49454f),
            primary: color(&p.primary, 0x9aa7ff),
            on_primary: color(&p.on_primary, 0x171e4b),
            tertiary: color(&p.tertiary, 0xe2bada),
            error: color(&p.error, 0xffb4ab),
        }
    }
}

/// A focusable button without content. `rem` is the surface's root font size.
pub(super) fn control(label: impl Into<String>, colors: Colors, rem: f32) -> El {
    rune::row()
        .role("button")
        .label(label)
        .center()
        .radius(rem * 0.375)
        .px(rem * 0.5)
        .py(rem * 0.25)
        .fill(colors.raised.into())
        .focus_ring(1., 1., colors.primary.into())
        .cursor(rune::Cursor::Pointer)
}

/// `control` with its label as text, highlighted under the pointer. `path` styles the text.
pub(super) fn button(path: &str, label: &str, colors: Colors, rem: f32) -> El {
    control(label, colors, rem)
        .hover_fill(colors.primary.alpha(0.35).into())
        .child(styles::text(path, label, rem))
}

/// A level bar as GTK draws one: `path` is the bar's node and `fill` its inner node's name.
pub(super) fn meter(fraction: f32, colors: Colors, path: &str, fill: &str, rem: f32) -> El {
    let trough = format!("{path} trough");
    let height = rem * 0.32;
    let bar = rune::row()
        .w_full()
        .h(height)
        .radius(height / 2.)
        .fill(colors.raised.into());
    let level = rune::el()
        .w_frac(fraction.clamp(0., 1.))
        .h_full()
        .radius(height / 2.)
        .fill(colors.primary.into());
    styles::apply(&trough, bar).child(styles::apply(&format!("{trough} {fill}"), level))
}

/// Run a blocking action off the UI thread unless the session locks first.
pub(super) fn run(action: impl FnOnce(&ActionPermit) -> Result<()> + Send + 'static) {
    if let Some(permit) = action_permit() {
        run_permitted(permit, action);
    }
}

pub(super) fn run_permitted(
    permit: ActionPermit,
    action: impl FnOnce(&ActionPermit) -> Result<()> + Send + 'static,
) {
    ui::work(move || dispatch_action(&permit, action));
}

fn dispatch_action(permit: &ActionPermit, action: impl FnOnce(&ActionPermit) -> Result<()>) {
    if permit.is_current()
        && let Err(error) = action(permit)
    {
        log::warn!("shell action failed: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_action_cannot_dispatch_during_lock_or_after_release() {
        let gate = std::sync::Arc::new(crate::tarragon::ActionGate::default());
        let calls = std::cell::RefCell::new(Vec::new());
        let queue = |name| {
            let calls = &calls;
            let permit = gate.permit();
            move || {
                dispatch_action(&permit, move |_| {
                    calls.borrow_mut().push(name);
                    Ok(())
                })
            }
        };
        let already_started = queue("already started");
        let while_locked = queue("queued before lock, drained while locked");
        let after_release = queue("queued before lock, drained after release");
        already_started();
        gate.set_locked(true);
        while_locked();
        gate.set_locked(false);
        after_release();
        queue("fresh")();
        assert_eq!(*calls.borrow(), ["already started", "fresh"]);
    }

    #[test]
    fn rounded_input_leaves_the_corners_click_through() {
        let mut region = Vec::new();
        rounded_region(rect(10., 5., 224., 32.), 16., 16., &mut region);
        let accepts = |x: f32, y: f32| region.iter().any(|r| r.contains(x + 10., y + 5.));
        assert!(accepts(1., 16.) && accepts(112., 1.) && accepts(112., 31.));
        assert!(!accepts(0., 0.) && !accepts(223., 31.) && !accepts(112., 60.));
    }
}
