use std::rc::Rc;

use gpui::{
    App, Bounds, Context, DisplayId, Div, ElementId, FontWeight, HoverListenerMode, Pixels, Rgba,
    Role, Size, Stateful, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle,
    WindowKind, WindowOptions, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px, rgb, size, uniform_list,
};

use super::{PillNotice, Surface, hover};
use crate::{
    config::{AppConfig, NotificationPosition},
    gpui_shell::{icons::Icon, island::rounded_region, notification_command, styles},
    notifications::{CloseReason, NotificationCommand},
    state::{Notification, NotificationIdentity, Palette, Urgency},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Colors {
    surface: Rgba,
    text: Rgba,
    muted: Rgba,
    accent: Rgba,
    outline: Rgba,
    error: Rgba,
}

impl From<&Palette> for Colors {
    fn from(p: &Palette) -> Self {
        let color = |s: &str, fallback| Rgba::try_from(s).unwrap_or_else(|_| rgb(fallback));
        Self {
            surface: color(&p.surface, 0x17151a),
            text: color(&p.on_surface, 0xe6e0e9),
            muted: color(&p.on_surface_variant, 0xcac4d0),
            accent: color(&p.primary, 0xd0bcff),
            outline: color(&p.outline_variant, 0x49454f),
            error: color(&p.error, 0xffb4ab),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Style {
    colors: Colors,
    scale: f32,
}

impl Style {
    pub(super) fn new(config: &AppConfig, width: Pixels, colors: Colors) -> Self {
        let configured = config.shell.scale as f32;
        Self {
            colors,
            scale: if configured.is_finite() && configured > 0. {
                configured
            } else {
                (f32::from(width) / 2560.).clamp(1., 1.45)
            },
        }
    }

    fn px(self, value: f32) -> Pixels {
        px((value * self.scale).round())
    }
}

impl PillNotice {
    pub(in crate::gpui_shell) fn element(&self, cx: &App) -> Stateful<Div> {
        const PILL: &str = "box.island-surface box.notification-content";
        let n = &self.notice;
        let target = n.identity();
        let style = self.style;
        let c = style.colors;
        let activate = n.default_action().map_or_else(
            || dismiss(target),
            |action| NotificationCommand::InvokeAction {
                target,
                action_key: action.key.clone(),
            },
        );
        let text = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .truncate()
                    .font_family("monospace")
                    .font_weight(FontWeight::BOLD)
                    .text_size(style.px(18.))
                    .line_height(style.px(19.))
                    .map(|s| styles::apply(cx, &format!("{PILL} label.notification-app"), s))
                    .child(preview(&n.summary, 200)),
            )
            .when(!n.body.is_empty(), |s| {
                s.child(
                    div()
                        .truncate()
                        .text_size(style.px(14.))
                        .line_height(style.px(15.))
                        .text_color(c.muted)
                        .map(|s| styles::apply(cx, &format!("{PILL} label.notification-body"), s))
                        .child(preview(&n.body, 240)),
                )
            });
        let pill = control(
            ("notice-pill", target.revision),
            format!("{}: {}", preview(&n.app_name, 80), preview(&n.summary, 200)),
            activate,
        )
        .size_full()
        .flex()
        .items_center()
        .gap(style.px(12.))
        .pl(style.px(16.))
        .pr(style.px(8.))
        .overflow_hidden()
        .text_color(c.text)
        .map(|s| styles::apply(cx, PILL, s))
        .focus_visible(move |s| s.bg(c.outline))
        .child(styles::foreign(
            cx,
            n.app_icon.as_deref(),
            Icon::Bell,
            &format!("{PILL} image.notification-icon"),
            style.px(32.),
            c.accent,
        ))
        .child(text);
        interactive_row(pill, self.display, target, !self.overlay)
    }
}

#[derive(PartialEq)]
pub(super) struct ToastStack {
    display: DisplayId,
    style: Style,
    rows: Vec<Rc<Notification>>,
    pill: bool,
    layer: LayerShellOptions,
    size: Size<Pixels>,
    max_height: Pixels,
    gap: Pixels,
}

impl ToastStack {
    pub(super) fn new(
        display: DisplayId,
        rows: Vec<Rc<Notification>>,
        config: &AppConfig,
        output: Size<Pixels>,
        style: Style,
        overlay: bool,
    ) -> Self {
        use NotificationPosition::*;
        let position = config.notifications.position;
        let pill = position == Pill;
        debug_assert!(!pill || overlay);
        let anchor = match position {
            Pill | BelowPill => Anchor::TOP,
            TopLeft => Anchor::TOP | Anchor::LEFT,
            TopRight => Anchor::TOP | Anchor::RIGHT,
            BottomLeft => Anchor::BOTTOM | Anchor::LEFT,
            BottomRight => Anchor::BOTTOM | Anchor::RIGHT,
        };
        let gap = style.px(config.notifications.gap.max(0) as f32);
        let edge = style.px(config.notifications.margin.max(0) as f32);
        let top = style.px(config.shell.top_margin as f32);
        let x = if position.is_corner() { edge } else { px(0.) }
            .min((output.width - px(1.)).max(px(0.)));
        let y = match position {
            Pill => top,
            BelowPill => top + style.px(32.) + gap,
            _ => edge,
        }
        .min((output.height - px(1.)).max(px(0.)));
        let inset = |a, value| if anchor.contains(a) { value } else { px(0.) };
        let max_height = (output.height - y.max(px(0.))).max(px(1.));
        let size = size(
            style
                .px(if pill { 280. } else { 320. })
                .min(output.width - x)
                .max(px(1.)),
            style
                .px(if pill { 36. } else { 58. })
                .min(max_height)
                .max(px(1.)),
        );
        let layer = LayerShellOptions {
            namespace: if pill {
                "mithshell-notification-overlay"
            } else {
                "mithshell-notifications"
            }
            .into(),
            layer: if overlay { Layer::Overlay } else { Layer::Top },
            anchor,
            margin: Some((
                inset(Anchor::TOP, y),
                inset(Anchor::RIGHT, x),
                inset(Anchor::BOTTOM, y),
                inset(Anchor::LEFT, x),
            )),
            // Centered surfaces use physical island coordinates; respecting its
            // exclusive zone here would count the island height twice.
            exclusive_zone: Some(px(if position.is_corner() { 0. } else { -1. })),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        };
        Self {
            display,
            style,
            rows,
            pill,
            layer,
            size,
            max_height,
            gap,
        }
    }

    pub(super) fn present(
        self,
        old: Option<WindowHandle<Self>>,
        bounds: Bounds<Pixels>,
        cx: &mut App,
    ) -> anyhow::Result<WindowHandle<Self>> {
        if let Some(handle) = old {
            if let Ok(previous) = handle.read(cx) {
                let mut same_geometry = previous.layer.clone();
                let same_layer = same_geometry.layer == self.layer.layer;
                same_geometry.layer = self.layer.layer;
                if *previous == self {
                    return Ok(handle);
                }
                if same_geometry == self.layer
                    && (same_layer
                        || handle.update(cx, |_, window, _| {
                            window
                                .set_layer_role(self.layer.layer, self.layer.keyboard_interactivity)
                        })?)
                {
                    handle.update(cx, |old, window, cx| {
                        if old.size != self.size {
                            window.resize(self.size);
                        }
                        *old = self;
                        cx.notify();
                    })?;
                    return Ok(handle);
                }
            }
            let _ = handle.update(cx, |_, w, _| w.remove_window());
        }
        cx.open_window(
            WindowOptions {
                display_id: Some(self.display),
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    bounds.origin,
                    self.size,
                ))),
                app_id: Some("mithshell".into()),
                titlebar: None,
                focus: false,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                window_background: WindowBackgroundAppearance::Transparent,
                kind: WindowKind::LayerShell(self.layer.clone()),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    if self.pill {
                        set_pill_input_region(window);
                        cx.observe_window_bounds(window, |_, window, _| {
                            set_pill_input_region(window)
                        })
                        .detach();
                    }
                    self
                })
            },
        )
    }
}

fn set_pill_input_region(window: &Window) {
    let size = window.viewport_size();
    let radius = size.height / 2.;
    let mut region = Vec::new();
    rounded_region(
        Bounds::new(Default::default(), size),
        radius,
        radius,
        &mut region,
    );
    window.set_input_region(Some(&region));
}

impl Render for ToastStack {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = div().id("notice-stack").size_full().overflow_hidden();
        let c = self.style.colors;
        if self.pill {
            let pill = PillNotice {
                notice: self.rows[0].clone(),
                display: self.display,
                style: self.style,
                overlay: true,
            };
            return root
                .rounded_full()
                .border_1()
                .border_color(c.outline)
                .bg(c.surface)
                .map(|s| styles::apply(cx, "box.island-surface", s))
                .child(pill.element(cx));
        }
        let max_height = self.max_height;
        // Measure the real wrapped rows, including fonts/actions, in the same
        // layout used for input. Only a stack taller than its output scrolls.
        let content = div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .map(|s| styles::apply(cx, "box.notification-stack", s))
            .children(self.rows.iter().enumerate().map(|(index, notice)| {
                // Allow the drop shadow into the following gap, but never
                // over a neighboring toast's text, icon or controls.
                div()
                    .w_full()
                    .flex_none()
                    .overflow_hidden()
                    .when(index + 1 < self.rows.len(), |row| row.pb(self.gap))
                    .child(card(notice, self.style, self.display, cx))
            }));
        root.flex().flex_col().overflow_y_scroll().child(
            div()
                .w_full()
                .flex_none()
                .on_children_prepainted(move |bounds, window, _| {
                    let Some(row_stack) = bounds.first() else {
                        return;
                    };
                    let height = row_stack.size.height.ceil().max(px(1.)).min(max_height);
                    let viewport = window.viewport_size();
                    if viewport.height != height {
                        window.resize(size(viewport.width, height));
                    }
                })
                .child(content),
        )
    }
}

// Bound text shaping independently of the unabridged worker payload and action keys.
fn preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut result: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

fn dismiss(target: NotificationIdentity) -> NotificationCommand {
    NotificationCommand::Close {
        target,
        reason: CloseReason::Dismissed,
    }
}

fn control(id: impl Into<ElementId>, label: String, command: NotificationCommand) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            notification_command(cx, command.clone());
        })
}

fn interactive_row(
    row: Stateful<Div>,
    display: DisplayId,
    target: NotificationIdentity,
    embedded: bool,
) -> Stateful<Div> {
    let set_hover = move |entered: bool, window: &Window, cx: &mut App| {
        let surface = if embedded {
            Surface::Island
        } else {
            Surface::Popup(window.window_handle().window_id())
        };
        // GPUI can hit-test the last window-local coordinates after wl_pointer.leave.
        hover(
            display,
            target,
            surface,
            entered && window.is_window_hovered(),
            cx,
        );
    };
    row.hover_listener_mode(HoverListenerMode::InputModalityIndependent)
        .on_hover(move |entered, window, cx| {
            set_hover(*entered, window, cx);
        })
        .on_mouse_move(move |_, window, cx| set_hover(true, window, cx))
        .on_aux_click(move |event, _, cx| {
            if event.is_secondary() {
                cx.stop_propagation();
                notification_command(cx, dismiss(target));
            }
        })
}

fn card(n: &Rc<Notification>, style: Style, display: DisplayId, cx: &mut App) -> Stateful<Div> {
    let path = if n.urgency == Urgency::Critical {
        "box.notification-stack box.notification-toast.urgency-critical"
    } else {
        "box.notification-stack box.notification-toast"
    };
    let target = n.identity();
    let c = style.colors;
    let mut text = div()
        .id("notice-text")
        .min_w_0()
        .flex()
        .flex_col()
        .gap(style.px(2.))
        .child(
            div()
                .truncate()
                .text_size(style.px(20.))
                .line_height(style.px(24.))
                .font_weight(FontWeight::BOLD)
                .map(|s| styles::apply(cx, &format!("{path} label.notification-toast-summary"), s))
                .child(preview(&n.summary, 200)),
        )
        .when(!n.body.is_empty(), |s| {
            s.child(
                div()
                    .line_clamp(3)
                    .overflow_hidden()
                    .text_size(style.px(16.))
                    .line_height(style.px(20.))
                    .text_color(c.muted)
                    .map(|s| styles::apply(cx, &format!("{path} label.notification-toast-body"), s))
                    .child(preview(&n.body, 1024)),
            )
        });
    if let Some(default) = n.default_action() {
        text = text
            .role(Role::Button)
            .aria_label(preview(default.display_label(), 100))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                notification_command(
                    cx,
                    NotificationCommand::InvokeAction {
                        target,
                        action_key: "default".into(),
                    },
                );
            });
    }
    let mut column = div().flex_1().min_w_0().flex().flex_col().child(text);
    if !n.actions.is_empty() {
        let height = style.px(26.) * n.actions.len().min(2) as f32;
        let n = n.clone();
        column = column.child(
            uniform_list("actions", n.actions.len(), move |range, _, _| {
                range
                    .map(|i| {
                        let action = &n.actions[i];
                        let label = preview(action.display_label(), 100);
                        control(
                            ("action", i),
                            label.clone(),
                            NotificationCommand::InvokeAction {
                                target,
                                action_key: action.key.clone(),
                            },
                        )
                        .h(style.px(26.))
                        .line_height(style.px(26.))
                        .text_size(style.px(14.))
                        .text_color(c.accent)
                        .hover(|s| s.underline())
                        .focus_visible(|s| s.underline())
                        .truncate()
                        .child(label)
                    })
                    .collect()
            })
            .w_full()
            .h(height)
            .flex_none(),
        );
    }
    let close_path = format!("{path} button.notification-toast-close");
    let close = control("dismiss", "Dismiss notification".into(), dismiss(target))
        .size(style.px(28.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(style.px(8.))
        .map(|s| styles::apply(cx, &close_path, s))
        .hover(|s| styles::apply(cx, &format!("{close_path}:hover"), s))
        .focus_visible(move |s| s.bg(c.outline))
        .child(styles::chrome(
            cx,
            Icon::Close,
            &close_path,
            "",
            style.px(16.),
            c.muted,
        ));
    let row = div()
        .id(("notice", target.revision))
        .aria_label(preview(&n.app_name, 80))
        .w_full()
        .flex_none()
        .flex()
        .items_start()
        .gap(style.px(10.))
        .py(style.px(12.))
        .px(style.px(14.))
        .rounded(style.px(16.))
        .border_1()
        .border_color(if n.urgency == Urgency::Critical {
            c.error
        } else {
            c.outline
        })
        .bg(c.surface)
        .text_color(c.text)
        .overflow_hidden()
        .map(|s| styles::apply(cx, path, s))
        .child(styles::foreign(
            cx,
            n.app_icon.as_deref(),
            Icon::Bell,
            &format!("{path} image.notification-toast-icon"),
            style.px(32.),
            c.accent,
        ))
        .child(column)
        .child(close);
    interactive_row(row, display, target, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn below_pill_and_fullscreen_overlay_use_the_same_scaled_origin_as_the_island() {
        let mut config = AppConfig::default();
        config.shell.top_margin = 12;
        config.shell.exclusive_zone = 90;
        config.shell.scale = 0.75;
        config.notifications.gap = 8;
        let display = DisplayId::new(1);
        let output = size(px(1920.), px(1080.));
        let colors = Colors::from(&crate::theme::generate(&config.theme).unwrap());
        let style = Style::new(&config, output.width, colors);
        config.notifications.position = NotificationPosition::BelowPill;
        let stack = ToastStack::new(display, vec![], &config, output, style, false);
        assert_eq!(stack.layer.anchor, Anchor::TOP);
        assert_eq!(stack.layer.margin.unwrap().0, px(9. + 24. + 6.));
        assert_eq!(stack.layer.exclusive_zone, Some(px(-1.)));
        assert_eq!(stack.size.width, px(240.));
        config.notifications.position = NotificationPosition::Pill;
        let overlay = ToastStack::new(display, vec![], &config, output, style, true);
        assert_eq!(overlay.layer.layer, Layer::Overlay);
        assert_eq!(overlay.layer.margin.unwrap().0, px(9.));
        assert_eq!(overlay.size, size(px(210.), px(27.)));
        config.shell.scale = 0.;
        assert_eq!(Style::new(&config, px(3840.), colors).scale, 1.45);
    }
}
