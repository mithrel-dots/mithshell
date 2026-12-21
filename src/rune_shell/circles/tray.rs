use std::{cell::RefCell, iter, rc::Rc};

use rune::El;

use super::surface::border_width;
use crate::{
    circle::{Mode, compact_preview_layout},
    config::{TrayCompactStyle, TrayConfig},
    rune_shell::{kit::Colors, styles, tray_ui::TrayUi, ui::Handle},
    state::TrayItem,
};

pub(super) struct Metrics {
    pub width: f64,
    button: f32,
    icon: f32,
    gap: f32,
    pad: f32,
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
        button,
        icon,
        gap,
        pad,
    }
}

/// The count, with the first icons around it.
fn compact(items: &[TrayItem], config: &TrayConfig, scale: f32, colors: Colors, path: &str) -> El {
    let count = items.len();
    let positions = if config.compact_style == TrayCompactStyle::CountWithIcons {
        compact_preview_layout(f64::from(scale), count.min(config.max_compact_icons))
    } else {
        Vec::new()
    };
    let label = if !positions.is_empty() && positions.len() < count {
        format!("+{}", count - positions.len())
    } else {
        count.to_string()
    };
    let side = (32. * scale).ceil() - 2. * border_width(scale);
    let icons = items.iter().zip(positions).map(|(item, (x, y, size))| {
        let size = size as f32;
        let origin = (side - size) / 2.;
        styles::tray(
            item,
            &format!("{path} stack overlay image"),
            size,
            colors.text,
        )
        .el()
        .key(item.key.as_str())
        .absolute(origin + x as f32, origin + y as f32)
    });
    rune::row()
        .role("group")
        .label(format!("System tray: {count}"))
        .size(side, side)
        .center()
        .child(styles::label(
            &format!("{path} stack overlay label.circle-tray-count.circle-scaled-text"),
            label,
            scale * 14.,
            400.,
            colors.text,
        ))
        .children(icons)
}

#[allow(clippy::too_many_arguments)] // plain view plumbing; a params struct adds no clarity
pub(super) fn view(
    items: &[TrayItem],
    ui: &Rc<RefCell<TrayUi>>,
    surface: &Handle,
    config: &TrayConfig,
    mode: Mode,
    row_opacity: f32,
    scale: f32,
    colors: Colors,
    path: &str,
) -> El {
    let page = || rune::row().absolute(0., 0.).w_full().h_full();
    let mut pages = rune::el().w_full().h_full();
    if row_opacity < 1. {
        pages = pages.child(
            page()
                .key("count")
                .center()
                .opacity(1. - row_opacity)
                .child(compact(items, config, scale, colors, path)),
        );
    }
    if row_opacity <= 0. && mode == Mode::Compact {
        return pages;
    }
    let m = metrics(scale, items.len(), config.max_expanded_icons);
    let parent = format!("{path} stack scrolledwindow viewport box");
    // `TrayUi::scroll` spaces its buttons as in the pill.
    let gap = 3. * scale;
    let end = || rune::el().w(m.pad - border_width(scale) - gap);
    let buttons = items.iter().enumerate().map(|(i, item)| {
        TrayUi::button(ui, surface, item, m.icon, colors.text, Some(&parent))
            .size(m.button, m.button)
            .ml(if i == 0 { 0. } else { m.gap - gap })
    });
    let buttons = iter::once(end()).chain(buttons).chain(iter::once(end()));
    let row = page()
        .key("icons")
        .role("group")
        .label("System tray")
        .items_center()
        .opacity(row_opacity)
        .child(
            TrayUi::scroll("circle-tray", buttons, scale, colors)
                .w_full()
                .h_full(),
        );
    pages.child(if mode == Mode::Compact {
        row.inert()
    } else {
        row
    })
}
