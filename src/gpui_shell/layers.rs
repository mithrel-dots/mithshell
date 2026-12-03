//! Output-pinned layer windows. Keep the root entity across native role changes.

mod dismiss;
mod osd;
pub(super) use dismiss::{Dismissal, is_escape};
pub(super) use osd::FullscreenOsd;

use std::{cell::Cell, rc::Rc};

use super::outputs::Outputs;
use anyhow::{Context as _, Result};
use gpui::{
    App, AsyncApp, Bounds, Context, DisplayId, Entity, Pixels, Size, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
    layer_shell::{KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Role {
    #[default]
    Resting,
    /// The island alongside an independent launcher or expanded side module.
    Raised,
    /// Revealed tray controls must receive the opening press on the same
    /// native parent that will own the xdg_popup grab. Hover has no catcher.
    MenuAnchor,
    /// Keep a grabbed tray popup's parent mapped with its original keyboard role.
    GrabParent,
    /// An explicitly expanded side module.
    Popup,
    /// Dashboard, weather or search: Escape must work without a second click.
    Modal,
}

impl Role {
    fn native(self, popup: KeyboardInteractivity) -> (Layer, KeyboardInteractivity) {
        match self {
            Self::Resting => (Layer::Top, KeyboardInteractivity::None),
            Self::Raised => (Layer::Overlay, KeyboardInteractivity::None),
            Self::MenuAnchor | Self::GrabParent => (Layer::Overlay, popup),
            Self::Popup | Self::Modal => (Layer::Overlay, KeyboardInteractivity::Exclusive),
        }
    }

    fn dismissible(self) -> bool {
        matches!(self, Self::Modal | Self::Popup)
    }
}

pub(super) fn options(
    display: DisplayId,
    extent: Size<Pixels>,
    layer: LayerShellOptions,
    cx: &App,
) -> Result<WindowOptions> {
    // GPUI otherwise silently substitutes the primary display for a stale ID.
    let output = cx
        .find_display(display)
        .context("layer output disconnected")?;
    Ok(WindowOptions {
        display_id: Some(display),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            output.bounds().origin,
            extent,
        ))),
        titlebar: None,
        app_id: Some("mithshell".into()),
        focus: false,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        kind: WindowKind::LayerShell(layer),
        ..Default::default()
    })
}

/// Keep this handle in the output map and in asynchronous callbacks. Look up
/// the current native window when delivering an IPC command or timer.
pub(super) type LayerHandle<V> = Rc<Cell<WindowHandle<V>>>;

pub(super) struct LayerHost<V> {
    pub(super) window: LayerHandle<V>,
    display: DisplayId,
    layer: LayerShellOptions,
    extent: Size<Pixels>,
    active: Role,
    local: Role,
    companions: usize,
    pending: bool,
    outside: Option<Dismissal>,
}

pub(super) trait LayerView: Render + Sized {
    const THROTTLE_WHEN_INACTIVE: bool = true;
    const RETAIN_NATIVE_LAYER: bool = false;

    fn layer_host(&mut self) -> &mut LayerHost<Self>;
    /// Restore the view's input shape, focus and window-bound observers.
    fn attach_layer(&mut self, window: &mut Window, cx: &mut Context<Self>);
    /// LayerHost automatically enrolls Modal and Popup; return true to handle Escape before dismissal.
    fn before_escape(&mut self, _: &mut Window, _: &mut Context<Self>) -> bool {
        false
    }
    fn dismiss_layer(&mut self, window: &mut Window, cx: &mut Context<Self>);
}

impl<V: LayerView> LayerHost<V> {
    pub(super) fn options(
        display: DisplayId,
        extent: Size<Pixels>,
        layer: LayerShellOptions,
        cx: &App,
    ) -> Result<WindowOptions> {
        let mut options = options(display, extent, layer, cx)?;
        if !V::THROTTLE_WHEN_INACTIVE {
            options.inactive_frame_interval = None;
        }
        Ok(options)
    }

    /// Update the mapped surface and remember its geometry for later role changes.
    pub(super) fn set_top_geometry(&mut self, top: Pixels, zone: Pixels, window: &Window) {
        let margin = (top, px(0.), px(0.), px(0.));
        if self.layer.margin != Some(margin) {
            self.layer.margin = Some(margin);
            window.set_layer_margin(margin);
        }
        if self.layer.exclusive_zone != Some(zone) {
            self.layer.exclusive_zone = Some(zone);
            window.set_exclusive_zone(zone);
        }
    }

    /// Start with an output-pinned Top layer with no keyboard interactivity.
    pub(super) fn new(display: DisplayId, layer: LayerShellOptions, window: &Window) -> Self {
        Self {
            window: Rc::new(Cell::new(WindowHandle::new(
                window.window_handle().window_id(),
            ))),
            display,
            layer,
            extent: window.viewport_size(),
            active: Role::Resting,
            local: Role::Resting,
            companions: 0,
            pending: false,
            outside: None,
        }
    }

    pub(super) fn request(
        &mut self,
        role: Role,
        extent: Size<Pixels>,
        window: &Window,
        cx: &mut Context<V>,
    ) {
        self.extent = extent;
        self.local = role;
        self.reconcile(window, cx);
    }

    /// Hold this lease in an independent launcher, full circle or separate
    /// popup for as long as it owns dismissal. Dropping the last lease restores
    /// the *current* island page's role, including after detach or hot-unplug.
    pub(super) fn companion(island: &LayerHandle<V>, cx: &mut App) -> Entity<()> {
        let island = island.clone();
        cx.new(|cx| {
            let opening = island.clone();
            cx.defer(move |cx| {
                let _ = opening.get().update(cx, |view, window, cx| {
                    let host = view.layer_host();
                    host.companions += 1;
                    host.reconcile(window, cx);
                });
            });
            cx.on_release(move |_, cx| {
                cx.defer(move |cx| {
                    let _ = island.get().update(cx, |view, window, cx| {
                        let host = view.layer_host();
                        host.companions -= 1;
                        host.reconcile(window, cx);
                    });
                })
            })
            .detach();
        })
    }

    pub(super) fn desired(&self) -> Role {
        if self.companions != 0 && self.local == Role::Resting {
            Role::Raised
        } else {
            self.local
        }
    }

    fn reconcile(&mut self, window: &Window, cx: &mut Context<V>) {
        if self.pending || self.active == self.desired() {
            return;
        }
        self.pending = true;
        let entity = cx.entity();
        // open_window draws synchronously. Release the current entity borrow first.
        window.defer(cx, move |old, cx| {
            if let Err(error) = Self::remount(entity, old, cx) {
                log::warn!("cannot change shell layer: {error:#}");
            }
        });
    }

    fn remount(entity: Entity<V>, old: &mut Window, cx: &mut App) -> Result<()> {
        let next = entity.update(cx, |view, cx| -> Result<_> {
            let host = view.layer_host();
            host.pending = false;
            let role = host.desired();
            if host.active == role {
                return Ok(None);
            }
            let target = host.window.clone();
            let outside = Self::enroll(
                role,
                move || target.get(),
                cx,
                V::before_escape,
                V::dismiss_layer,
            )?;
            let popup_keyboard = cx.global::<Outputs>().island_keyboard();
            let native = role.native(popup_keyboard);
            // Preserve the parent of a newly grabbed popup. Once it closes,
            // unmap that parent so the compositor repicks the surface under
            // a stationary pointer, including a remaining history catcher.
            if !(host.active == Role::GrabParent && role == Role::MenuAnchor)
                && (host.active.native(popup_keyboard) == native
                    || V::RETAIN_NATIVE_LAYER && old.set_layer_role(native.0, native.1))
            {
                host.active = role;
                if let Some(dismissal) = &outside {
                    dismissal.attach(old);
                }
                host.outside = outside;
                cx.notify();
                return Ok(None);
            }
            let mut layer = host.layer.clone();
            (layer.layer, layer.keyboard_interactivity) = native;
            Ok(Some((
                Self::options(host.display, host.extent, layer, cx)?,
                role,
                outside,
            )))
        })?;
        if let Some((options, role, outside)) = next {
            cx.open_window(options, |window, cx| {
                entity.update(cx, |view, cx| {
                    let host = view.layer_host();
                    host.window
                        .set(WindowHandle::new(window.window_handle().window_id()));
                    host.active = role;
                    if let Some(dismissal) = &outside {
                        dismissal.attach(window);
                    }
                    host.outside = outside;
                    view.attach_layer(window, cx);
                });
                entity
            })?;
            old.remove_window();
        }
        Ok(())
    }
}

impl<V: Render> LayerHost<V> {
    pub(super) fn enroll(
        role: Role,
        window: impl Fn() -> WindowHandle<V> + 'static,
        cx: &mut App,
        before_escape: fn(&mut V, &mut Window, &mut Context<V>) -> bool,
        dismiss: fn(&mut V, &mut Window, &mut Context<V>),
    ) -> Result<Option<Dismissal>> {
        if !role.dismissible() {
            return Ok(None);
        }
        let window = Rc::new(window);
        let target = window.clone();
        Dismissal::layer(
            role,
            move || window().window_id(),
            cx,
            move |escape, cx| {
                let _ = target().update(cx, |view, window, cx| {
                    if !escape || !before_escape(view, window, cx) {
                        dismiss(view, window, cx);
                    }
                });
            },
        )
        .map(Some)
    }
}

/// GPUI window handles do not own their windows. A catcher or passive overlay
/// must disappear even if its owner is closed by the compositor, not the UI.
struct OwnedWindow<V: Render> {
    handle: WindowHandle<V>,
    app: AsyncApp,
}

impl<V: Render> Drop for OwnedWindow<V> {
    fn drop(&mut self) {
        let handle = self.handle;
        // This can run inside a click on the very window we have to close.
        self.app
            .spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            })
            .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_open_panels_claim_exclusive_keyboard_and_dismiss() {
        for (role, layer, keyboard, catcher) in [
            (
                Role::Resting,
                Layer::Top,
                KeyboardInteractivity::None,
                false,
            ),
            (
                Role::Raised,
                Layer::Overlay,
                KeyboardInteractivity::None,
                false,
            ),
            (
                Role::MenuAnchor,
                Layer::Overlay,
                KeyboardInteractivity::OnDemand,
                false,
            ),
            (
                Role::GrabParent,
                Layer::Overlay,
                KeyboardInteractivity::OnDemand,
                false,
            ),
            (
                Role::Popup,
                Layer::Overlay,
                KeyboardInteractivity::Exclusive,
                true,
            ),
            (
                Role::Modal,
                Layer::Overlay,
                KeyboardInteractivity::Exclusive,
                true,
            ),
        ] {
            assert_eq!(
                role.native(KeyboardInteractivity::OnDemand),
                (layer, keyboard)
            );
            assert_eq!(role.dismissible(), catcher);
        }
        for role in [Role::MenuAnchor, Role::GrabParent] {
            assert_eq!(
                role.native(KeyboardInteractivity::None),
                (Layer::Overlay, KeyboardInteractivity::None)
            );
        }
    }
}
