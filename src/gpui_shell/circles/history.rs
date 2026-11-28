//! Retained delivery history. Every row action captures the revision displayed
//! to the user, including when the sender reuses its notification ID.
use gpui::{App, Context, Div, FontWeight, Role, Stateful, div, prelude::*, px, rems};

use super::surface::Circle;
use crate::{
    circle::{Event, Mode},
    gpui_shell::{
        Shell,
        icons::Icon,
        island::{Colors, button, control, tip},
        notification_command, request_from_island, styles,
    },
    ipc::IpcCommand,
    notifications::{CloseReason, NotificationCommand, format_inhibition_remaining},
    state::{Notification, NotificationIdentity, Urgency},
};

#[derive(Default, PartialEq)]
pub(super) struct Inhibition {
    active: bool,
    remaining: Option<String>,
}

impl Inhibition {
    pub(super) fn read(cx: &App) -> Self {
        let (active, remaining) = cx
            .try_global::<Shell>()
            .map(|shell| shell.notices.inhibition())
            .unwrap_or_default();
        Self {
            active,
            remaining: remaining.map(format_inhibition_remaining),
        }
    }
}

fn dismiss(target: NotificationIdentity, cx: &App) {
    notification_command(
        cx,
        NotificationCommand::Close {
            target,
            reason: CloseReason::Dismissed,
        },
    );
}

fn row(
    n: &Notification,
    preview: bool,
    scale: f32,
    colors: Colors,
    page: &str,
    cx: &mut App,
) -> Stateful<Div> {
    let target = n.identity();
    let urgency = if n.urgency == Urgency::Critical {
        ".urgency-critical"
    } else {
        ""
    };
    let path = format!("{page} box box.notification-row{urgency}");
    let summary = format!("{path} box label.notification-row-summary.circle-scaled-text");
    let body = format!("{path} box label.notification-row-body.circle-scaled-text");
    let dismiss_path = format!("{path} button.notification-row-dismiss");
    let mut text = div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(rems(0.125))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .map(|d| styles::apply(cx, &summary, d))
                .child(n.summary.clone()),
        );
    if !n.body.is_empty() {
        text = text.child(
            div()
                .text_color(colors.muted)
                .when(preview, |d| d.line_clamp(3))
                .map(|d| styles::apply(cx, &body, d))
                .child(n.body.clone()),
        );
    }
    for action in n
        .default_action()
        .into_iter()
        .chain(n.actions.iter().filter(|a| a.key != "default"))
    {
        let key = action.key.clone();
        text = text.child(
            button(key.clone(), action.display_label().to_owned(), colors).on_click(
                move |_, _, cx| {
                    cx.stop_propagation();
                    notification_command(
                        cx,
                        NotificationCommand::InvokeAction {
                            target,
                            action_key: key.clone(),
                        },
                    );
                },
            ),
        );
    }
    div()
        .id(("notification", target.revision))
        .w_full()
        .flex_none()
        .flex()
        .items_start()
        .gap(rems(0.5))
        .p(rems(0.375))
        .rounded_md()
        .bg(colors.card)
        .when(n.urgency == Urgency::Critical, |d| {
            d.border_1().border_color(gpui::rgb(0xffb4ab))
        })
        .map(|d| styles::apply(cx, &path, d))
        .hover(|s| styles::apply(cx, &format!("{path}:hover"), s))
        .child(styles::foreign(
            cx,
            n.app_icon.as_deref(),
            Icon::Bell,
            &format!("{path} image.notification-row-icon"),
            px(18. * scale),
            colors.primary,
        ))
        .child(text)
        .child(
            div()
                .id("dismiss")
                .role(Role::Button)
                .aria_label(format!("Dismiss {}", n.summary))
                .tooltip(tip("Dismiss notification", colors))
                .tab_stop(true)
                .focusable()
                .cursor_pointer()
                .flex_none()
                .p(rems(0.125))
                .rounded_md()
                .map(|s| styles::apply(cx, &dismiss_path, s))
                .hover(|d| styles::apply(cx, &format!("{dismiss_path}:hover"), d.bg(colors.raised)))
                .focus_visible(|d| {
                    styles::apply(
                        cx,
                        &format!("{dismiss_path}:focus:focus-visible"),
                        d.bg(colors.raised),
                    )
                })
                .child(styles::chrome(
                    cx,
                    Icon::Close,
                    &dismiss_path,
                    "",
                    px(16. * scale),
                    colors.muted,
                ))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    dismiss(target, cx);
                }),
        )
}

#[allow(clippy::too_many_arguments)] // plain render/open plumbing; a params struct adds no clarity
pub(super) fn render(
    rows: &[Notification],
    preview_count: usize,
    mode: Mode,
    scale: f32,
    colors: Colors,
    dnd: &Inhibition,
    surface: &str,
    cx: &mut Context<Circle>,
) -> Div {
    let open = cx.listener(|view, _, window, cx| view.event(Event::OpenFull, window, cx));
    if mode == Mode::Compact {
        let compact = format!("{surface} stack box.notification-circle-compact");
        return div().size_full().child(
            div()
                .id("open-history")
                .role(Role::Button)
                .aria_label(format!("Open notification history: {}", rows.len()))
                .tab_stop(true)
                .focusable()
                .cursor_pointer()
                .on_click(open)
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .gap(rems(0.08))
                .map(|d| styles::apply(cx, &compact, d))
                .child(styles::chrome(
                    cx,
                    Icon::Bell,
                    &compact,
                    ".notification-circle-bell",
                    px(16. * scale),
                    colors.primary,
                ))
                .child(styles::apply(
                    cx,
                    &format!("{compact} label.notification-count.circle-scaled-text"),
                    div().text_size(rems(0.7)).child(rows.len().to_string()),
                )),
        );
    }
    let preview = mode == Mode::HoverExpanded;
    let page = format!("{surface} stack scrolledwindow viewport box");
    let close = format!("{page} box button.close-button");
    let head_button = |id: &'static str, label: &'static str, path: &str| {
        let d = styles::apply(cx, path, control(id, label.into(), colors)).child(label);
        d.hover(|s| styles::apply(cx, &format!("{path}:hover"), s))
    };
    let mut list = div().w_full().flex().flex_col().gap(rems(0.25));
    let header = if preview {
        div()
            .id("preview-header")
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .min_h(rems(1.875))
            .child("Notifications")
            .child(head_button("view-all", "View all", &close).on_click(open))
    } else {
        let targets: Vec<_> = rows.iter().map(Notification::identity).collect();
        let active = dnd.active;
        div()
            .id("history-controls")
            .flex()
            .flex_wrap()
            .gap(rems(0.375))
            .items_center()
            .child(div().flex_1().min_w(rems(5.)).child("Notification history"))
            .child(
                head_button("clear", "Clear all", &close).on_click(move |_, _, cx| {
                    for &target in &targets {
                        dismiss(target, cx);
                    }
                }),
            )
            .child(
                head_button(
                    "inhibit",
                    "Inhibit",
                    &if active {
                        format!("{close}:checked")
                    } else {
                        close
                    },
                )
                .role(Role::CheckBox)
                .aria_toggled(active.into())
                .on_click(|_, _, cx| {
                    request_from_island(IpcCommand::Inhibit { duration_ms: None }, cx);
                }),
            )
            .when_some(dnd.remaining.clone(), |d, label| {
                d.child(styles::apply(
                    cx,
                    &format!("{page} box label.notification-inhibit-remaining.circle-scaled-text"),
                    div().child(label),
                ))
            })
    };
    list = list.child(header);
    let count = if preview {
        rows.len().min(preview_count)
    } else {
        rows.len()
    };
    div().size_full().child(
        div()
            .id(if preview {
                "history-preview"
            } else {
                "full-history"
            })
            .size_full()
            .overflow_y_scroll()
            .px(rems(0.5))
            .py(rems(0.25))
            .child(
                list.children(
                    rows[..count]
                        .iter()
                        .map(|n| row(n, preview, scale, colors, &page, cx)),
                ),
            ),
    )
}
