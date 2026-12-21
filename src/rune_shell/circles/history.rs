//! Retained delivery history. Every row action captures the revision displayed
//! to the user, including when the sender reuses its notification ID.
use std::rc::Rc;

use rune::{El, ScrollSpec, Tx};

use crate::{
    circle::Mode,
    ipc::IpcCommand,
    notifications::{CloseReason, NotificationCommand, format_inhibition_remaining},
    rune_shell::{
        icons::Icon,
        kit::{self, Colors},
        notices, notification_command, request_from_island, styles,
        ui::State,
    },
    state::{Notification, NotificationIdentity, Urgency},
};

#[derive(Default, PartialEq)]
pub(super) struct Inhibition {
    active: bool,
    remaining: Option<String>,
}

impl Inhibition {
    pub(super) fn read() -> Self {
        let (active, remaining) = notices::displayed_inhibition().unwrap_or_default();
        Self {
            active,
            remaining: remaining.map(format_inhibition_remaining),
        }
    }
}

fn dismiss(target: NotificationIdentity) {
    notification_command(NotificationCommand::Close {
        target,
        reason: CloseReason::Dismissed,
    });
}

fn row(
    n: &Notification,
    preview: bool,
    scale: f32,
    text_size: f32,
    colors: Colors,
    page: &str,
) -> El {
    let target = n.identity();
    let rem = 16. * scale;
    let urgency = if n.urgency == Urgency::Critical {
        ".urgency-critical"
    } else {
        ""
    };
    let path = format!("{page} box box.notification-row{urgency}");
    let mut text = rune::col().grow(1.).shrink().gap(rem * 0.125).child(
        styles::label(
            &format!("{path} box label.notification-row-summary.circle-scaled-text"),
            n.summary.as_str(),
            text_size,
            600.,
            colors.text,
        )
        .wrap(),
    );
    if !n.body.is_empty() {
        let body = styles::label(
            &format!("{path} box label.notification-row-body.circle-scaled-text"),
            n.body.as_str(),
            text_size,
            400.,
            colors.muted,
        )
        .wrap();
        text = text.child(if preview { body.max_lines(3) } else { body });
    }
    for action in n
        .default_action()
        .into_iter()
        .chain(n.actions.iter().filter(|a| a.key != "default"))
    {
        let key = action.key.clone();
        let label = action.display_label();
        text = text.child(
            kit::control(label, colors, rem)
                .key(key.as_str())
                .hover_fill(colors.primary.alpha(0.35).into())
                .on_press(move |_: &mut State, _: &mut Tx| {
                    notification_command(NotificationCommand::InvokeAction {
                        target,
                        action_key: key.clone(),
                    });
                })
                .child(styles::text(
                    &format!("{path} box button label"),
                    label,
                    text_size,
                )),
        );
    }
    let close = format!("{path} button.notification-row-dismiss");
    let close_focus = format!("{close}:focus:focus-visible");
    let close = styles::hover(
        &close,
        rune::row()
            .key("dismiss")
            .role("button")
            .label(format!("Dismiss {}", n.summary))
            .help("Dismiss notification")
            .padding(rem * 0.125)
            .radius(rem * 0.375)
            .hover_fill(colors.raised.into())
            .focus_ring(
                1.,
                0.,
                styles::foreground(&close_focus, colors.muted).into(),
            )
            .cursor(rune::Cursor::Pointer),
    )
    .on_press(move |_: &mut State, _: &mut Tx| dismiss(target))
    .child(styles::chrome(Icon::Close, &close, "", 16. * scale, colors.muted).el());
    let mut row = rune::row()
        .key(format!("notification-{}", target.revision))
        .w_full()
        .items_start()
        .gap(rem * 0.5)
        .padding(rem * 0.375)
        .radius(rem * 0.375)
        .fill(colors.card.into());
    if n.urgency == Urgency::Critical {
        row = row.border(1., styles::rgb(0xffb4ab).into()).border_layout();
    }
    styles::hover(&path, row)
        .child(
            styles::foreign(
                n.app_icon.as_deref(),
                Icon::Bell,
                &format!("{path} image.notification-row-icon"),
                18. * scale,
                colors.primary,
            )
            .el(),
        )
        .child(text)
        .child(close)
}

type Open = Rc<dyn Fn(&mut State, &mut Tx)>;

fn compact(count: usize, scale: f32, colors: Colors, path: &str, open: Open) -> El {
    let path = format!("{path} stack box.notification-circle-compact");
    let rem = 16. * scale;
    styles::apply(
        &path,
        rune::row()
            .key("open-history")
            .role("button")
            .label(format!("Open notification history: {count}"))
            .cursor(rune::Cursor::Pointer)
            .focus_ring(1., 0., colors.primary.into())
            .on_press(move |state: &mut State, tx: &mut Tx| open(state, tx))
            .w_full()
            .h_full()
            .center()
            .gap(rem * 0.08),
    )
    .child(
        styles::chrome(
            Icon::Bell,
            &path,
            ".notification-circle-bell",
            rem,
            colors.primary,
        )
        .el(),
    )
    .child(styles::label(
        &format!("{path} label.notification-count.circle-scaled-text"),
        count.to_string(),
        rem * 0.7,
        400.,
        colors.text,
    ))
}

#[allow(clippy::too_many_arguments)] // plain view plumbing; a params struct adds no clarity
pub(super) fn view(
    rows: &[Notification],
    preview_count: usize,
    mode: Mode,
    scale: f32,
    text_size: f32,
    colors: Colors,
    dnd: &Inhibition,
    path: &str,
    open: Open,
) -> El {
    if mode == Mode::Compact {
        return compact(rows.len(), scale, colors, path, open);
    }
    let rem = 16. * scale;
    let preview = mode == Mode::HoverExpanded;
    let page = format!("{path} stack scrolledwindow viewport box");
    let button = format!("{page} box button.close-button");
    let head_button = |label: &'static str, path: &str| {
        styles::hover(path, kit::control(label, colors, rem).key(label)).child(styles::text(
            &format!("{path} label"),
            label,
            text_size,
        ))
    };
    let title = |text: &'static str| styles::text(&format!("{page} label"), text, text_size);
    let header = if preview {
        rune::row()
            .key("preview-header")
            .w_full()
            .items_center()
            .justify_between()
            .min_h(rem * 1.875)
            .child(title("Notifications"))
            .child(
                head_button("View all", &button)
                    .on_press(move |state: &mut State, tx: &mut Tx| open(state, tx)),
            )
    } else {
        let targets: Vec<_> = rows.iter().map(Notification::identity).collect();
        let inhibit = if dnd.active {
            format!("{button}:checked")
        } else {
            button.clone()
        };
        rune::row()
            .key("history-controls")
            .w_full()
            .flex_wrap()
            .gap(rem * 0.375)
            .items_center()
            .child(title("Notification history").grow(1.).min_w(rem * 5.))
            .child(
                head_button("Clear all", &button).on_press(move |_: &mut State, _: &mut Tx| {
                    for &target in &targets {
                        dismiss(target);
                    }
                }),
            )
            .child(
                head_button("Inhibit", &inhibit)
                    .role("checkbox")
                    .checked(dnd.active)
                    .on_press(|_: &mut State, _: &mut Tx| {
                        request_from_island(IpcCommand::Inhibit { duration_ms: None });
                    }),
            )
            .children(dnd.remaining.as_deref().map(|label| {
                let path =
                    format!("{page} box label.notification-inhibit-remaining.circle-scaled-text");
                styles::text(&path, label, text_size)
            }))
    };
    let shown = if preview {
        rows.len().min(preview_count)
    } else {
        rows.len()
    };
    let rows = rows[..shown]
        .iter()
        .map(|n| row(n, preview, scale, text_size, colors, &page));
    rune::col()
        .key(if preview {
            "history-preview"
        } else {
            "full-history"
        })
        .w_full()
        .h_full()
        .scroll(ScrollSpec::default())
        .px(rem * 0.5)
        .py(rem * 0.25)
        .gap(rem * 0.25)
        .child(header)
        .children(rows)
}
