//! Cards of the dashboard, peek and weather pages.

use rune::{El, Key, ScrollSpec};

use super::{
    content::{self, Dashboard, Forecast, Hardware, NotificationRow},
    *,
};
use crate::{
    kdeconnect,
    notifications::{CloseReason, NotificationCommand},
    rune_shell::notification_command,
    state::{BatteryState, NotificationAction, NotificationIdentity, PhoneState},
};

/// Plain card text. It has the interface font: a path through the surface or to a `label`
/// would give it the pill's or the stats'.
const TEXT: &str = "box.island-panel-viewport box.dashboard-content text";
const STAT: &str = "box.island-panel-viewport box.dashboard-content box.hardware-stat";
const ROW: &str = "box.dashboard-content box.dashboard-only-row";

impl Island {
    pub(super) fn tabs(&self, me: &Me<Self>, selected: Tab, header: &Header) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let stat = |name, value: String| {
            rune::col()
                .child(caption(name, colors, rem))
                .child(text(value, colors, rem))
        };
        let tab = |tab: Tab, other: Tab| {
            let (key, page, help) = tab.parts();
            let selected = selected == tab;
            let button = kit::control(key, colors, rem);
            let (button, ink) = if selected {
                (button.fill(colors.primary.into()), colors.on_primary)
            } else {
                let hover = colors.primary.alpha(0.35);
                (button.hover_fill(hover.into()), colors.text)
            };
            button
                .key(key)
                .role("tab")
                .a11y_selected(selected)
                .help(help)
                .focus_ring(1., -3., ink.into())
                .on_press(me.on(move |island, _| island.show(page())))
                .on_key(me.on_key(move |island, event, tx| {
                    let (key, page, _) = match event.key {
                        Key::Left | Key::Right => other,
                        Key::Home => Tab::Dashboard,
                        Key::End => Tab::Weather,
                        _ => return false,
                    }
                    .parts();
                    island.show(page());
                    island.blur = false;
                    tx.focus(key, true);
                    true
                }))
                .child(tinted(key, ink, rem))
        };
        rune::row()
            .role("tablist")
            .label("Dashboard or Weather")
            .items_center()
            .w_full()
            .min_h(rem * 2.5)
            .gap(rem)
            .cursor(rune::Cursor::Pointer)
            .on_background_press(me.on(|island, _| island.show(Page::Compact)))
            // A drag across the header is not a click.
            .on_drag_any(|_, tx| tx.live_only())
            .child(stat("UPTIME", age(header.uptime)))
            .child(
                stat("LAST UPDATE", update_age(header.last_update))
                    .grow(1.)
                    .help(
                        "Age since the newest installed package record in pacman's local database",
                    ),
            )
            .child(tab(Tab::Dashboard, Tab::Weather))
            .child(tab(Tab::Weather, Tab::Dashboard))
    }

    /// `width` is the live inner width of the panel.
    pub(super) fn hardware(&self, data: &Hardware, width: f32) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let hardware = &data.stats;
        let stat = |name: &'static str, icon, value: String, fraction| {
            styles::apply(STAT, card(rune::col(), colors, rem))
                .grow(1.)
                .shrink()
                .child(
                    row(rem)
                        .child(self.icon(icon, 16., colors.primary))
                        .child(caption(name, colors, rem).truncate()),
                )
                .child(
                    styles::label(
                        &format!("{STAT} label.hardware-value"),
                        value,
                        rem * 0.95,
                        700.,
                        colors.primary,
                    )
                    .truncate(),
                )
                .child(kit::meter(
                    fraction,
                    colors,
                    &format!("{STAT} progressbar.hardware-progress"),
                    "progress",
                    rem,
                ))
        };
        let cpu = hardware
            .cpu_percent
            .map_or_else(|| "—".to_owned(), |p| format!("{p:.0}%"));
        let cpu = match hardware.cpu_temperature_celsius {
            Some(t) => format!("{cpu} · {t:.0}°C"),
            None => cpu,
        };
        let (ram, used) = match hardware.memory_used_bytes.zip(hardware.memory_total_bytes) {
            Some((used, total)) if total != 0 => (
                format!(
                    "{:.1} / {:.1} GiB",
                    used as f64 / 1_073_741_824.,
                    total as f64 / 1_073_741_824.
                ),
                used as f32 / total as f32,
            ),
            _ => ("—".into(), 0.),
        };
        let network = [
            ("↓", hardware.network_receive_bytes_per_second),
            ("↑", hardware.network_transmit_bytes_per_second),
        ];
        let controllers = data.steam_controllers.len();
        stack(rem)
            .w(width)
            .clip_rounded(0.)
            .child(
                row(rem)
                    .child(stat(
                        "CPU",
                        Icon::Cpu,
                        cpu,
                        hardware.cpu_percent.unwrap_or_default() as f32 / 100.,
                    ))
                    .child(stat("RAM", Icon::Memory, ram, used)),
            )
            .child(
                styles::apply(
                    "box.island-panel-viewport box.dashboard-content box.hardware-network",
                    card(rune::row().items_center(), colors, rem),
                )
                .gap(rem)
                .child(caption("NET", colors, rem))
                .children(
                    network.map(|(arrow, bytes)| {
                        text(format!("{arrow} {}", rate(bytes)), colors, rem)
                    }),
                ),
            )
            .children(data.phones.iter().map(|phone| self.phone(phone)))
            .children(
                data.steam_controllers
                    .iter()
                    .enumerate()
                    .map(|(index, battery)| self.steam_controller(index, controllers, battery)),
            )
    }

    pub(super) fn dashboard(&self, me: &Me<Self>, data: &Dashboard) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let workspace = data
            .workspace
            .map_or_else(|| "--".to_owned(), |id| id.to_string());
        let title = if data.window_title.is_empty() {
            "Quiet desktop"
        } else {
            &data.window_title
        };
        let mut workspaces = styles::apply(ROW, card(row(rem), colors, rem))
            .gap(rem * 0.5)
            .child(
                rune::col()
                    .grow(1.)
                    .shrink()
                    .child(
                        caption(
                            &format!("{}  //  WORKSPACE {workspace}", data.workspace_monitor),
                            colors,
                            rem,
                        )
                        .truncate(),
                    )
                    .child(strong(title, colors, rem).truncate()),
            );
        if !data.workspaces.is_empty() {
            workspaces = workspaces.child(
                rune::col().gap(rem * 0.25).items_end().children(
                    data.workspaces
                        .chunks(workspace_columns(data.workspaces.len()))
                        .map(|chips| {
                            rune::row()
                                .items_center()
                                .gap(rem * 0.25)
                                .children(chips.iter().map(|chip| self.workspace(me, chip, false)))
                        }),
                ),
            );
        }
        let mut body = styles::apply(
            "box.island-surface box.island-panel-viewport box.dashboard-content",
            stack(rem),
        )
        .child(workspaces)
        .child(styles::apply(
            ROW,
            self.audio(me, data.audio, data.brightness.as_ref()),
        ));
        if !data.tray.is_empty() {
            let size = self.layout.scaled(18.);
            body = body.child(
                styles::apply(ROW, card(rune::col(), colors, rem))
                    .child(caption("SYSTEM TRAY", colors, rem))
                    .child(row(rem).flex_wrap().children(data.tray.iter().map(|item| {
                        TrayUi::button(&self.tray_ui, me.surface(), item, size, colors.text, None)
                    }))),
            );
        }
        let Some(notifications) = &data.notifications else {
            return body;
        };
        let history = styles::apply(ROW, card(rune::col(), colors, rem))
            .child(self.history_heading(notifications, data.inhibition.as_ref()));
        let list = rune::col()
            .key("history-list")
            .scroll(ScrollSpec::default())
            .drawn_rect_into(&self.history);
        let rows = stack(rem)
            .children(
                notifications
                    .is_empty()
                    .then(|| text("All caught up", colors, rem)),
            )
            .children(notifications.iter().map(|row| self.notification_row(row)));
        // The overview's column gives the history what its other cards leave.
        let (history, list) = if self.column.is_some() {
            let limit = self.layout.scaled(self.config.overview.history_height());
            (
                history.shrink().min_h(rem * 5.),
                list.shrink().min_h(0.).max_h(limit),
            )
        } else {
            let limit = self.layout.output.height / 3. - self.layout.scaled(42.);
            (history, list.max_h(limit.max(1.)))
        };
        body.child(history.child(list.child(rows)))
    }

    fn history_heading(
        &self,
        notifications: &[NotificationRow],
        inhibition: Option<&(bool, Option<String>)>,
    ) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let targets: Vec<_> = notifications.iter().map(|n| n.target).collect();
        let clear = "Clear notification history";
        let mut heading = row(rem)
            .child(caption("NOTIFICATIONS", colors, rem).grow(1.))
            .child(if targets.is_empty() {
                kit::control(clear, colors, rem)
                    .opacity(0.4)
                    .cursor(rune::Cursor::Default)
                    .disabled(true)
                    .child(self.icon(Icon::ClearAll, 16., colors.text))
            } else {
                self.icon_button(clear, Icon::ClearAll)
                    .on_press(move |_: &mut ui::State| {
                        targets.iter().copied().for_each(dismiss);
                    })
            });
        if let Some((active, remaining)) = inhibition {
            let label = if *active {
                "Allow notifications"
            } else {
                "Inhibit notifications"
            };
            let help = remaining.as_ref().map_or_else(
                || label.to_owned(),
                |t| format!("Allow notifications (inhibited for {t} more)"),
            );
            heading = heading
                .children(remaining.as_deref().map(|t| text(t, colors, rem)))
                .child(
                    self.icon_toggle(&help, Icon::BellOff, *active)
                        .label(label)
                        .on_press(|_: &mut ui::State| {
                            crate::rune_shell::request_from_island(IpcCommand::Inhibit {
                                duration_ms: None,
                            });
                        }),
                );
        }
        heading.child(text(notifications.len().to_string(), colors, rem))
    }

    fn notification_row(&self, notice: &NotificationRow) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let target = notice.target;
        let invoke = |action: &NotificationAction| {
            let key = action.key.clone();
            move |_: &mut ui::State| {
                notification_command(NotificationCommand::InvokeAction {
                    target,
                    action_key: key.clone(),
                });
            }
        };
        let mut body = rune::col()
            .on_secondary_press(move |_: &mut ui::State, _, _| dismiss(target))
            .child(
                row(rem)
                    .child(
                        tinted(notice.app.as_str(), colors.primary, rem)
                            .max_w(rem * 9.)
                            .truncate(),
                    )
                    .child(
                        tinted(relative_time(notice.received), colors.muted, rem)
                            .grow(1.)
                            .truncate()
                            .align(Align::End),
                    ),
            )
            .child(
                strong(&notice.summary, colors, rem)
                    .wrap()
                    .max_lines(content::HISTORY_SUMMARY_LINES),
            );
        if !notice.body.is_empty() {
            body = body.child(
                tinted(notice.body.as_str(), colors.muted, rem)
                    .wrap()
                    .max_lines(content::HISTORY_BODY_LINES),
            );
        }
        if let Some(action) = &notice.default_action {
            body = body
                .role("button")
                .label(format!("{}: {}", action.display_label(), notice.summary))
                .cursor(rune::Cursor::Pointer)
                .focus_ring(1., 0., colors.primary.into())
                .hover_fill(colors.raised.into())
                .on_press(invoke(action));
        }
        let column = rune::col()
            .grow(1.)
            .shrink()
            .gap(rem * 0.25)
            .child(body)
            .children(notice.actions.iter().map(|action| {
                let label = action.display_label();
                button(label, label, colors, rem).on_press(invoke(action))
            }));
        // Every row reserves the critical stripe so text stays aligned across urgencies.
        let stripe = if notice.critical {
            colors.error
        } else {
            styles::rgba(0)
        };
        rune::row()
            .key(format!("notification-row:{}", target.revision))
            .help(history_hint(notice.default_action.as_ref()))
            .items_start()
            .gap(rem * 0.5)
            .border_sides([0., 0., 0., 2.], stripe.into())
            .border_layout()
            .pl(rem * 0.5)
            .child(
                super::super::icons::foreign(
                    notice.icon.as_deref(),
                    Icon::Bell,
                    self.layout.scaled(22.),
                    colors.primary,
                )
                .el(),
            )
            .child(column)
            .child(
                self.icon_button("Dismiss notification", Icon::Close)
                    .label(format!("Dismiss notification: {}", notice.summary))
                    .on_press(move |_: &mut ui::State| dismiss(target)),
            )
    }

    fn steam_controller(&self, index: usize, count: usize, battery: &BatteryState) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let name = if count > 1 {
            format!("Steam Controller {}", index + 1)
        } else {
            "Steam Controller".to_owned()
        };
        let percent = battery.percent;
        let charging = battery.status == "Charging";
        let status = match battery.status.as_str() {
            "Charging" | "Full" => format!("{percent}% · {}", battery.status),
            _ => format!("{percent}%"),
        };
        let level = if percent <= 10 && !charging {
            colors.error
        } else {
            colors.primary
        };
        card(row(rem), colors, rem)
            .gap(rem * 0.5)
            .role("group")
            .label(format!("{name} battery, {status}"))
            .child(self.icon(Icon::Gamepad, 18., colors.primary))
            .child(text(name, colors, rem).grow(1.).truncate())
            .child(self.icon(Icon::Battery { percent, charging }, 16., level))
            .child(text(status, colors, rem))
    }

    fn phone(&self, phone: &PhoneState) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let status = if !phone.reachable {
            "Offline".to_owned()
        } else {
            phone.percent.map_or_else(
                || "Battery unavailable".into(),
                |p| {
                    if phone.charging {
                        format!("{p}% · Charging")
                    } else {
                        format!("{p}%")
                    }
                },
            )
        };
        let ring_help = if !phone.reachable {
            "Phone is offline"
        } else if !phone.can_ring {
            "Enable Find My Phone in KDE Connect to ring this device"
        } else {
            "Ring this phone"
        };
        let ring = button("Ring", "Ring", colors, rem).help(ring_help);
        let ring = if phone.reachable && phone.can_ring {
            let id = phone.id.clone();
            ring.on_press(move |_: &mut ui::State| {
                let id = id.clone();
                kit::run(move |permit| kdeconnect::ring_if(&id, &|| permit.is_current()));
            })
        } else {
            ring.opacity(0.45)
                .cursor(rune::Cursor::Default)
                .hover_fill(colors.raised.into())
                .disabled(true)
        };
        let signal = phone.cellular.as_ref().filter(|_| phone.reachable);
        let signal = signal.map(|signal| {
            let help = if signal.strength < 0 {
                "Cellular: no service".to_owned()
            } else {
                let network = signal.network_type.as_ref();
                format!(
                    "Cellular signal: {}/4{}",
                    signal.strength,
                    network.map_or(String::new(), |n| format!(" · {n}"))
                )
            };
            rune::row()
                .role("img")
                .label(help.as_str())
                .help(help)
                .items_end()
                .gap(rem * 0.125)
                .children((0..4).map(|i| {
                    let color = if i < signal.strength {
                        colors.primary
                    } else {
                        colors.outline
                    };
                    rune::el()
                        .size(rem * 0.1875, rem * (5 + i * 4) as f32 / 16.)
                        .fill(color.into())
                }))
        });
        let ink = if phone.reachable {
            colors.text
        } else {
            colors.muted
        };
        card(row(rem), colors, rem)
            .gap(rem * 0.5)
            .key(format!("phone:{}", phone.id))
            .child(self.icon(Icon::Phone, 18., colors.primary))
            .child(
                text(phone.name.as_str(), colors, rem)
                    .grow(1.)
                    .truncate()
                    .help(phone.name.as_str()),
            )
            .children(signal)
            .child(tinted(status.as_str(), ink, rem).help(status))
            .child(ring)
    }

    pub(super) fn forecast(&self, forecast: Option<&Forecast>, unavailable: bool) -> El {
        let (colors, rem) = (self.colors, self.rem());
        let Some(forecast) = forecast else {
            let provider = self.config.weather.provider.name().to_uppercase();
            return card(rune::col(), colors, rem)
                .child(caption(&format!("WEATHER  //  {provider}"), colors, rem))
                .child(
                    row(rem)
                        .child(text("Locating...", colors, rem).grow(1.))
                        .child(text("--°", colors, rem)),
                )
                .child(
                    row(rem)
                        .child(text("Waiting for the forecast", colors, rem))
                        .child(caption(weather_status(unavailable), colors, rem)),
                );
        };
        let provider = forecast.provider.to_uppercase();
        let current = card(rune::col(), colors, rem)
            .child(caption(&format!("WEATHER  //  {provider}"), colors, rem))
            .child(
                row(rem)
                    .child(
                        styles::label(
                            TEXT,
                            forecast.location.as_str(),
                            rem * 1.3,
                            700.,
                            colors.text,
                        )
                        .grow(1.)
                        .truncate(),
                    )
                    .child(visuals::weather_icon(
                        forecast.condition,
                        self.layout.scaled(44.),
                        colors,
                    ))
                    .child(styles::label(
                        TEXT,
                        format!("{}°", forecast.current),
                        rem * 1.6,
                        400.,
                        colors.tertiary,
                    )),
            )
            .child(
                row(rem)
                    .child(text(forecast.description.as_str(), colors, rem))
                    .child(caption(&format!("UPDATED  //  {provider}"), colors, rem)),
            );
        let days = forecast.days.iter().map(|day| {
            card(rune::col(), colors, rem)
                .grow(1.)
                .shrink()
                .items_center()
                .px(rem * 0.25)
                .help(day.description.as_str())
                .child(caption(&day.weekday, colors, rem))
                .child(visuals::weather_icon(
                    day.condition,
                    self.layout.scaled(24.),
                    colors,
                ))
                .child(tinted(day.high.as_str(), colors.primary, rem))
                .child(tinted(day.low.as_str(), colors.muted, rem))
        });
        stack(rem).child(current).child(row(rem).children(days))
    }

    pub(super) fn icon(&self, icon: Icon, size: f32, color: styles::Rgba) -> El {
        super::super::icons::chrome(
            icon,
            self.config.icons.style,
            self.layout.scaled(size),
            color,
        )
        .el()
    }
}

impl Tab {
    /// Its key and title, its page, and what its button does.
    fn parts(self) -> (&'static str, fn() -> Page, &'static str) {
        match self {
            Self::Dashboard => ("Dashboard", || Page::Dashboard, "Show dashboard"),
            Self::Weather => ("Weather", || Page::Weather, "Show weather forecast"),
        }
    }
}

fn dismiss(target: NotificationIdentity) {
    notification_command(NotificationCommand::Close {
        target,
        reason: CloseReason::Dismissed,
    });
}

pub(super) fn inhibition() -> Option<(bool, Option<String>)> {
    let (active, remaining) = notices::displayed_inhibition()?;
    Some((
        active,
        remaining.map(crate::notifications::format_inhibition_remaining),
    ))
}

fn relative_time(received: u64) -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(received);
    match elapsed {
        0..60 => "now".into(),
        60..3600 => format!("{}m", elapsed / 60),
        3600..86400 => format!("{}h", elapsed / 3600),
        _ => format!("{}d", elapsed / 86400),
    }
}

pub(super) fn age(minutes: Option<u64>) -> String {
    match minutes {
        Some(m) if m >= 1440 => format!("{}d {}h", m / 1440, m % 1440 / 60),
        Some(m) if m >= 60 => format!("{}h {}m", m / 60, m % 60),
        Some(m) => format!("{m}m"),
        None => "—".into(),
    }
}

pub(super) fn update_age(minutes: Option<u64>) -> String {
    match minutes {
        None => "n/a".into(),
        Some(0) => "just now".into(),
        Some(m) if m < 60 => format!("{m}m ago"),
        Some(m) if m < 1440 => format!("{}h ago", m / 60),
        Some(m) => format!("{}d ago", m / 1440),
    }
}

fn history_hint(action: Option<&NotificationAction>) -> String {
    match action {
        None => "Right-click to dismiss".into(),
        Some(a) if a.label.is_empty() => {
            "Left-click to activate  //  right-click to dismiss".into()
        }
        Some(a) => format!("{}  //  right-click to dismiss", a.label),
    }
}

fn weather_status(unavailable: bool) -> &'static str {
    if unavailable {
        "WEATHER UNAVAILABLE"
    } else {
        "FETCHING FORECAST"
    }
}

fn workspace_columns(shown: usize) -> usize {
    if shown <= 5 {
        shown.max(1)
    } else {
        shown.min(10).div_ceil(2)
    }
}

fn rate(bytes: Option<f64>) -> String {
    match bytes {
        Some(n) if n >= 1_048_576. => format!("{:.1} MiB/s", n / 1_048_576.),
        Some(n) if n >= 1024. => format!("{:.0} KiB/s", n / 1024.),
        Some(n) => format!("{n:.0} B/s"),
        None => "—".into(),
    }
}

pub(super) fn row(rem: f32) -> El {
    rune::row().items_center().gap(rem * 0.5)
}

fn stack(rem: f32) -> El {
    rune::col().gap(rem * 0.5)
}

/// `body` as a card.
pub(super) fn card(body: El, colors: Colors, rem: f32) -> El {
    body.gap(rem * 0.25)
        .px(rem * 0.75)
        .py(rem * 0.5)
        .radius(rem * 0.5)
        .fill(colors.card.into())
}

pub(super) fn caption(text: &str, colors: Colors, rem: f32) -> El {
    styles::label(TEXT, text, rem * 0.71, 600., colors.muted)
}

pub(super) fn text(content: impl rune::IntoTextStr, colors: Colors, rem: f32) -> El {
    tinted(content, colors.text, rem)
}

pub(super) fn tinted(content: impl rune::IntoTextStr, color: styles::Rgba, rem: f32) -> El {
    styles::label(TEXT, content, rem * 0.8, 400., color)
}

fn strong(content: &str, colors: Colors, rem: f32) -> El {
    styles::label(TEXT, content, rem * 0.8, 600., colors.text)
}

pub(super) fn bold(content: &str, colors: Colors, rem: f32) -> El {
    styles::label(TEXT, content, rem * 0.8, 700., colors.text)
}

pub(super) fn title(content: &str, colors: Colors, rem: f32) -> El {
    styles::label(TEXT, content, rem * 1.25, 700., colors.primary)
}

/// `label` names the button when its `shown` text is only a symbol.
pub(super) fn button(label: &str, shown: &str, colors: Colors, rem: f32) -> El {
    kit::control(label, colors, rem)
        .hover_fill(colors.primary.alpha(0.35).into())
        .child(text(shown, colors, rem))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_hint_matches_gtk() {
        let action = |label: &str| NotificationAction {
            key: "default".into(),
            label: label.into(),
        };
        assert_eq!(history_hint(None), "Right-click to dismiss");
        assert_eq!(
            history_hint(Some(&action(""))),
            "Left-click to activate  //  right-click to dismiss"
        );
        assert_eq!(
            history_hint(Some(&action("Open"))),
            "Open  //  right-click to dismiss"
        );
    }

    #[test]
    fn weather_status_distinguishes_failed_fetches() {
        assert_eq!(weather_status(true), "WEATHER UNAVAILABLE");
        assert_eq!(weather_status(false), "FETCHING FORECAST");
    }

    #[test]
    fn dashboard_workspace_rows_balance_after_five_and_never_exceed_ten() {
        assert_eq!(
            [1, 5, 6, 7, 9, 10, 11].map(workspace_columns),
            [1, 5, 3, 4, 5, 5, 5]
        );
    }
}
