use gpui::{
    App, DispatchPhase, Div, Entity, Pixels, Role, ScrollDelta, ScrollEvent, ScrollHandle, canvas,
    div, point, prelude::*, px,
};

use super::surface::border_width;
use crate::{
    circle::{Mode, compact_preview_layout},
    config::{TrayCompactStyle, TrayConfig},
    gpui_shell::{island::Colors, styles, tray_ui::TrayUi},
    state::TrayItem,
};

pub(super) struct Metrics {
    pub width: f64,
    button: Pixels,
    icon: Pixels,
    gap: Pixels,
    pad: Pixels,
}

pub(super) fn metrics(scale: f32, count: usize, limit: usize) -> Metrics {
    let icon = (14.4 * scale).round();
    let css_min = if scale >= 1.6 {
        26.
    } else if scale >= 1.35 {
        22.
    } else {
        18.
    };
    let button = icon.max(css_min) + 2.;
    let pad = (8. * scale).round();
    let gap = (4. * scale).round();
    let count = count.min(limit.max(1));
    let width = 2. * pad + button * count as f32 + gap * count.saturating_sub(1) as f32;
    Metrics {
        width: (f64::from(width) / f64::from(scale)).max(32.),
        button: px(button),
        icon: px(icon),
        pad: px(pad),
        gap: px(gap),
    }
}

#[allow(clippy::too_many_arguments)] // plain render/open plumbing; a params struct adds no clarity
pub(super) fn render(
    items: &[TrayItem],
    ui: &Entity<TrayUi>,
    config: &TrayConfig,
    mode: Mode,
    row_opacity: f32,
    scale: f32,
    colors: Colors,
    scroll: &ScrollHandle,
    surface: &str,
    cx: &App,
) -> Div {
    let mut pages = div().size_full().relative();
    if row_opacity < 1. {
        let count = items.len();
        let mut content = div()
            .id("tray-count")
            .role(Role::Group)
            .aria_label(format!("System tray: {count}"))
            .size(px((32. * scale).ceil()) - 2. * border_width(scale))
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(styles::apply(
                cx,
                &format!("{surface} stack overlay label.circle-tray-count.circle-scaled-text"),
                div().text_color(colors.text).child(count.to_string()),
            ));
        if config.compact_style == TrayCompactStyle::CountWithIcons {
            let positions =
                compact_preview_layout(f64::from(scale), count.min(config.max_compact_icons));
            for (item, (x, y, size)) in items.iter().zip(positions) {
                let origin =
                    (32. * scale).ceil() / 2. - f32::from(border_width(scale)) - size as f32 / 2.;
                content = content.child(
                    div()
                        .id(item.key.clone())
                        .absolute()
                        .left(px(origin + x as f32))
                        .top(px(origin + y as f32))
                        .child(styles::tray(
                            cx,
                            item,
                            &format!("{surface} stack overlay image"),
                            px(size as f32),
                            colors.text,
                        )),
                );
            }
        }
        pages = pages.child(
            div()
                .absolute()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .opacity(1. - row_opacity)
                .child(content),
        );
    }
    if row_opacity <= 0. && mode == Mode::Compact {
        return pages;
    }
    let m = metrics(scale, items.len(), config.max_expanded_icons);
    let row = div()
        .id("tray-scroll")
        .role(Role::Group)
        .aria_label("System tray")
        .size_full()
        .flex()
        .items_center()
        .overflow_x_scroll()
        .track_scroll(scroll)
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(m.gap)
                .px(m.pad - border_width(scale))
                .children(items.iter().map(|item| {
                    TrayUi::button(
                        ui,
                        item,
                        m.icon,
                        colors.text,
                        Some((cx, &format!("{surface} stack scrolledwindow viewport box"))),
                    )
                    .flex_none()
                    .size(m.button)
                })),
        );
    let scroll = scroll.clone();
    // GTK gives an overflowing row's viewport first refusal on the wheel.
    // Only when all icons fit should a wheel turn become an SNI Scroll call.
    pages
        .child(div().size_full().opacity(row_opacity).child(row))
        .when(mode != Mode::Compact, |pages| {
            pages.child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        let scroll = scroll.clone();
                        let view = window.current_view();
                        window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                            let max = scroll.max_offset().x;
                            if phase != DispatchPhase::Capture || max <= px(0.) {
                                return;
                            }
                            let delta = match event.delta {
                                ScrollDelta::Lines(p) => {
                                    let d = if p.x.abs() > p.y.abs() { p.x } else { p.y };
                                    scroll.bounds().size.width.max(px(96.)) * (d / 9.)
                                }
                                ScrollDelta::Pixels(p) => {
                                    if p.x.abs() > p.y.abs() {
                                        p.x
                                    } else {
                                        p.y
                                    }
                                }
                            };
                            let x = (scroll.offset().x + delta).clamp(-max, px(0.));
                            scroll.set_offset(point(x, px(0.)));
                            cx.stop_propagation();
                            cx.notify(view);
                        });
                    },
                )
                .absolute()
                .size_0(),
            )
        })
        .when(mode == Mode::Compact, |pages| {
            pages.child(div().absolute().inset_0().occlude())
        })
}
