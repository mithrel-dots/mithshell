use super::{
    content::{self, Dashboard, Forecast, Hardware, NotificationRow},
    *,
};
use crate::{
    gpui_shell::notification_command,
    kdeconnect,
    notifications::{CloseReason, NotificationCommand},
    state::{BatteryState, NotificationAction, PhoneState},
    system::AudioMutation,
};

impl Island {
    pub(super) fn tabs(&self, selected: Tab, header: &Header, cx: &Context<Self>) -> Stateful<Div> {
        let colors = self.colors;
        let stat = |label, value| stack().gap_0().child(caption(label, colors)).child(value);
        let last_update = stat("LAST UPDATE", update_age(header.last_update))
            .id("last-update")
            .tooltip(tip(
                "Age since the newest installed package record in pacman's local database",
                colors,
            ))
            .flex_1();
        row()
            .id("dashboard-tabs")
            .role(Role::TabList)
            .aria_label("Dashboard or Weather")
            .flex_shrink_0()
            .min_h(rems(2.5))
            .gap_4()
            .cursor_pointer()
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                // A drag across the header is not a click.
                if let gpui::ClickEvent::Mouse(m) = event
                    && (m.up.position - m.down.position).magnitude() > 4.
                {
                    return;
                }
                this.show(Page::Compact, window, cx)
            }))
            .child(stat("UPTIME", age(header.uptime)))
            .child(last_update)
            .children(
                [(Tab::Dashboard, "Dashboard"), (Tab::Weather, "Weather")].map(|(tab, label)| {
                    let handle = self.tabs_focus[usize::from(tab == Tab::Weather)].clone();
                    button(label, label, colors)
                        .tooltip(tip(
                            match tab {
                                Tab::Dashboard => "Show dashboard",
                                Tab::Weather => "Show weather forecast",
                            },
                            colors,
                        ))
                        .track_focus(&handle)
                        .role(Role::Tab)
                        .aria_selected(selected == tab)
                        .when(selected == tab, |s| {
                            s.bg(colors.primary).text_color(colors.on_primary)
                        })
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                            let weather = match event.keystroke.key.as_str() {
                                "left" | "right" => tab != Tab::Weather,
                                "home" => false,
                                "end" => true,
                                _ => return,
                            };
                            this.show(
                                if weather {
                                    Page::Weather
                                } else {
                                    Page::Dashboard
                                },
                                window,
                                cx,
                            );
                            window.focus(&this.tabs_focus[usize::from(weather)], cx);
                            cx.stop_propagation();
                        }))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.show(
                                match tab {
                                    Tab::Dashboard => Page::Dashboard,
                                    Tab::Weather => Page::Weather,
                                },
                                window,
                                cx,
                            )
                        }))
                }),
            )
    }

    pub(super) fn hardware(&self, data: &Hardware, width: Pixels, cx: &App) -> Div {
        let colors = self.colors;
        let hardware = &data.stats;
        let stat = |name: &'static str, icon, value: String, fraction| {
            card(colors)
                .id(name)
                .flex_1()
                .min_w_0()
                .map(|s| styles::apply(cx, "box.island-panel-viewport box.dashboard-content box.hardware-stat", s))
                .child(
                    row()
                        .child(icons::chrome(
                            icon,
                            self.config.icons.style,
                            self.layout.scaled(16.),
                            colors.primary,
                        ))
                        .child(caption(name, colors).truncate()),
                )
                .child(
                    div()
                        .text_size(rems(0.95))
                        .font_weight(FontWeight::BOLD)
                        .truncate()
                        .text_color(colors.primary)
                        .map(|s| {
                            styles::apply(
                                cx,
                                "box.island-panel-viewport box.dashboard-content box.hardware-stat label.hardware-value",
                                s,
                            )
                        })
                        .whitespace_nowrap()
                        .child(value),
                )
                .child(meter(
                    fraction,
                    colors,
                    cx,
                    "box.island-panel-viewport box.dashboard-content box.hardware-stat progressbar.hardware-progress",
                    "progress",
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
        stack()
            .w(width)
            .overflow_hidden()
            .child(
                row()
                    .child(stat(
                        "CPU",
                        Icon::Cpu,
                        cpu,
                        hardware.cpu_percent.unwrap_or_default() as f32 / 100.,
                    ))
                    .child(stat("RAM", Icon::Memory, ram, used)),
            )
            .child(
                card(colors)
                    .id("NET")
                    .map(|s| {
                        styles::apply(
                            cx,
                            "box.island-panel-viewport box.dashboard-content box.hardware-network",
                            s,
                        )
                    })
                    .flex_row()
                    .items_center()
                    .gap_4()
                    .child(caption("NET", colors))
                    .child(format!(
                        "↓ {}",
                        rate(hardware.network_receive_bytes_per_second)
                    ))
                    .child(format!(
                        "↑ {}",
                        rate(hardware.network_transmit_bytes_per_second)
                    )),
            )
            .children(data.phones.iter().map(|phone| self.phone(phone)))
            .children(
                data.steam_controllers
                    .iter()
                    .enumerate()
                    .map(|(index, battery)| {
                        self.steam_controller(index, data.steam_controllers.len(), battery)
                    }),
            )
    }

    pub(super) fn dashboard(&self, data: &Dashboard, cx: &Context<Self>) -> Div {
        let colors = self.colors;
        let dashboard_row =
            |row| styles::apply(cx, "box.dashboard-content box.dashboard-only-row", row);
        let workspace = data
            .workspace
            .map_or_else(|| "--".to_owned(), |id| id.to_string());
        let mut body = stack()
            .map(|s| {
                styles::apply(
                    cx,
                    "box.island-surface box.island-panel-viewport box.dashboard-content",
                    s,
                )
            })
            .child(
                dashboard_row(card(colors))
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        stack()
                            .flex_1()
                            .min_w_0()
                            .gap_0()
                            .child(
                                caption(
                                    &format!(
                                        "{}  //  WORKSPACE {workspace}",
                                        data.workspace_monitor
                                    ),
                                    colors,
                                )
                                .truncate(),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(if data.window_title.is_empty() {
                                        "Quiet desktop".to_owned()
                                    } else {
                                        data.window_title.clone()
                                    }),
                            ),
                    )
                    .when(!data.workspaces.is_empty(), |s| {
                        s.child(
                            stack().gap_1().items_end().children(
                                data.workspaces
                                    .chunks(workspace_columns(data.workspaces.len()))
                                    .map(|chips| {
                                        row().gap_1().children(
                                            chips
                                                .iter()
                                                .map(|chip| self.workspace(chip, false, cx)),
                                        )
                                    }),
                            ),
                        )
                    }),
            )
            .child(dashboard_row(self.audio(
                data.audio,
                data.brightness.as_ref(),
                cx,
            )));
        if !data.tray.is_empty() {
            body = body.child(
                dashboard_row(card(colors))
                    .child(caption("SYSTEM TRAY", colors))
                    .child(row().flex_wrap().children(data.tray.iter().map(|item| {
                        TrayUi::button(
                            &self.tray_ui,
                            item,
                            px(18. * self.layout.scale),
                            colors.text,
                            None,
                        )
                    }))),
            );
        }
        let Some(notifications) = &data.notifications else {
            return body;
        };
        let ids: Vec<_> = notifications.iter().map(|n| n.target).collect();
        let mut heading = row().child(caption("NOTIFICATIONS", colors).flex_1());
        heading = heading.child(if ids.is_empty() {
            // Shown but inert, as GTK's insensitive button.
            control("clear-history", "Clear notification history".into(), colors)
                .opacity(0.4)
                .cursor_default()
                .tab_stop(false)
                .child(icons::chrome(
                    Icon::ClearAll,
                    self.config.icons.style,
                    self.layout.scaled(16.),
                    colors.text,
                ))
        } else {
            self.icon_button(
                "clear-history",
                "Clear notification history",
                Icon::ClearAll,
            )
            .on_click(move |_, _, cx| {
                for &target in &ids {
                    dismiss(target, cx);
                }
            })
        });
        if let Some((active, remaining)) = &data.inhibition {
            let label = if *active {
                "Allow notifications"
            } else {
                "Inhibit notifications"
            };
            let help = remaining.as_ref().map_or_else(
                || label.to_owned(),
                |t| format!("Allow notifications (inhibited for {t} more)"),
            );
            heading = heading.children(remaining.clone()).child(
                self.icon_toggle("inhibit", help, Icon::BellOff, *active)
                    .aria_label(label)
                    .on_click(|_, _, cx| {
                        crate::gpui_shell::request_from_island(
                            IpcCommand::Inhibit { duration_ms: None },
                            cx,
                        )
                    }),
            );
        }
        body.child(
            dashboard_row(card(colors))
                .when(self.column.is_some(), |card| {
                    card.flex_initial().min_h(rems(5.))
                })
                .child(heading.flex_none().child(notifications.len().to_string()))
                .child(
                    div()
                        .id("history-list")
                        .track_scroll(&self.history_scroll)
                        .overflow_y_scroll()
                        .max_h(if self.column.is_some() {
                            self.layout.scaled(self.config.overview.history_height())
                        } else {
                            (self.layout.output.height / 3. - self.layout.scaled(42.)).max(px(1.))
                        })
                        .when(self.column.is_some(), |list| list.min_h_0().flex_initial())
                        .child(
                            stack()
                                .when(notifications.is_empty(), |s| s.child("All caught up"))
                                .children(notifications.iter().map(|n| self.notification_row(n))),
                        ),
                ),
        )
    }

    fn notification_row(&self, notice: &NotificationRow) -> Stateful<Div> {
        let colors = self.colors;
        let target = notice.target;
        let body = stack()
            .id(("notification-body", target.revision))
            .min_w_0()
            .flex_1()
            .gap_0()
            .on_mouse_up(MouseButton::Right, move |_, _, cx| dismiss(target, cx))
            .child(
                row()
                    .child(
                        div()
                            .max_w(rems(9.))
                            .truncate()
                            .text_color(colors.primary)
                            .child(notice.app.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_right()
                            .text_color(colors.muted)
                            .child(relative_time(notice.received)),
                    ),
            )
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_ellipsis()
                    .line_clamp(content::HISTORY_SUMMARY_LINES)
                    .child(notice.summary.clone()),
            )
            .when(!notice.body.is_empty(), |s| {
                s.child(
                    div()
                        .text_color(colors.muted)
                        .text_ellipsis()
                        .line_clamp(content::HISTORY_BODY_LINES)
                        .child(notice.body.clone()),
                )
            })
            .when_some(notice.default_action.as_ref(), |s, action| {
                let key = action.key.clone();
                s.role(Role::Button)
                    .aria_label(format!("{}: {}", action.display_label(), notice.summary))
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .hover(move |s| s.bg(colors.raised))
                    .focus_visible(move |s| s.bg(colors.raised))
                    .on_click(move |_, _, cx| {
                        notification_command(
                            cx,
                            NotificationCommand::InvokeAction {
                                target,
                                action_key: key.clone(),
                            },
                        )
                    })
            });
        let column = stack().flex_1().min_w_0().gap_1().child(body).children(
            notice.actions.iter().enumerate().map(|(index, action)| {
                let key = action.key.clone();
                button(
                    format!("action:{}:{index}", target.revision),
                    action.display_label().to_owned(),
                    colors,
                )
                .on_click(move |_, _, cx| {
                    notification_command(
                        cx,
                        NotificationCommand::InvokeAction {
                            target,
                            action_key: key.clone(),
                        },
                    )
                })
            }),
        );
        row()
            .id(("notification-row", target.revision))
            .tooltip(tip(history_hint(notice.default_action.as_ref()), colors))
            .items_start()
            // Every row reserves the critical stripe so text stays aligned across urgencies.
            .border_l_2()
            .pl_2()
            .border_color(if notice.critical {
                colors.error
            } else {
                gpui::transparent_black().into()
            })
            .child(icons::foreign(
                notice.icon.as_deref(),
                Icon::Bell,
                self.layout.scaled(22.),
                colors.primary,
            ))
            .child(column)
            .child(
                self.icon_button(
                    ("notification-dismiss", target.revision),
                    "Dismiss notification",
                    Icon::Close,
                )
                .flex_shrink_0()
                .aria_label(format!("Dismiss notification: {}", notice.summary))
                .on_click(move |_, _, cx| {
                    notification_command(
                        cx,
                        NotificationCommand::Close {
                            target,
                            reason: CloseReason::Dismissed,
                        },
                    )
                }),
            )
    }

    fn steam_controller(
        &self,
        index: usize,
        count: usize,
        battery: &BatteryState,
    ) -> Stateful<Div> {
        let colors = self.colors;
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
        card(colors)
            .id(("steam-controller", index))
            .role(Role::Group)
            .aria_label(format!("{name} battery, {status}"))
            .flex_row()
            .gap_2()
            .items_center()
            .child(icons::chrome(
                Icon::Gamepad,
                self.config.icons.style,
                self.layout.scaled(18.),
                colors.primary,
            ))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(icons::chrome(
                Icon::Battery { percent, charging },
                self.config.icons.style,
                self.layout.scaled(16.),
                if percent <= 10 && !charging {
                    colors.error
                } else {
                    colors.primary
                },
            ))
            .child(div().flex_none().child(status))
    }

    fn phone(&self, phone: &PhoneState) -> Stateful<Div> {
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
        let colors = self.colors;
        let id = phone.id.clone();
        let ring_help = if !phone.reachable {
            "Phone is offline"
        } else if !phone.can_ring {
            "Enable Find My Phone in KDE Connect to ring this device"
        } else {
            "Ring this phone"
        };
        let ring = div()
            .id(format!("ring:{id}"))
            .role(Role::Button)
            .aria_label("Ring")
            .aria_description(ring_help)
            .tooltip(tip(ring_help, colors))
            .bg(colors.raised)
            .rounded_md()
            .px_2()
            .py_1()
            .child("Ring");
        let ring = if phone.reachable && phone.can_ring {
            ring.focusable()
                .tab_stop(true)
                .cursor_pointer()
                .focus_visible(move |s| s.bg(colors.primary).text_color(colors.on_primary))
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    run(cx, move |permit| {
                        kdeconnect::ring_if(&id, &|| permit.is_current())
                    });
                })
        } else {
            ring.opacity(0.45)
        };
        card(colors)
            .id((ElementId::from("phone"), phone.id.clone()))
            .flex_row()
            .gap_2()
            .items_center()
            .child(icons::chrome(
                Icon::Phone,
                self.config.icons.style,
                self.layout.scaled(18.),
                colors.primary,
            ))
            .child(
                div()
                    .id(format!("phone-name:{}", phone.id))
                    .tooltip(tip(phone.name.clone(), colors))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(phone.name.clone()),
            )
            .when_some(
                phone.cellular.as_ref().filter(|_| phone.reachable),
                |s, signal| {
                    let help = if signal.strength < 0 {
                        "Cellular: no service".to_owned()
                    } else {
                        format!(
                            "Cellular signal: {}/4{}",
                            signal.strength,
                            signal
                                .network_type
                                .as_ref()
                                .map_or(String::new(), |n| format!(" · {n}"))
                        )
                    };
                    s.child(
                        row()
                            .id(format!("signal:{}", phone.id))
                            .role(Role::Image)
                            .aria_label(help.clone())
                            .tooltip(tip(help, colors))
                            .items_end()
                            .gap(rems(0.125))
                            .children((0..4).map(|i| {
                                div().w(rems(0.1875)).h(rems((5 + i * 4) as f32 / 16.)).bg(
                                    if i < signal.strength {
                                        colors.primary
                                    } else {
                                        colors.outline
                                    },
                                )
                            })),
                    )
                },
            )
            .child(
                div()
                    .id(format!("phone-status:{}", phone.id))
                    .tooltip(tip(status.clone(), colors))
                    .when(!phone.reachable, |d| d.text_color(colors.muted))
                    .child(status),
            )
            .child(ring)
    }

    pub(super) fn forecast(&self, forecast: Option<&Forecast>, unavailable: bool) -> Div {
        let colors = self.colors;
        let Some(forecast) = forecast else {
            return card(colors)
                .child(caption(
                    &format!(
                        "WEATHER  //  {}",
                        self.config.weather.provider.name().to_uppercase()
                    ),
                    colors,
                ))
                .child(
                    row()
                        .child(div().flex_1().child("Locating..."))
                        .child("--°"),
                )
                .child(
                    row()
                        .child("Waiting for the forecast")
                        .child(caption(weather_status(unavailable), colors)),
                );
        };
        stack()
            .child(
                card(colors)
                    .child(caption(
                        &format!("WEATHER  //  {}", forecast.provider.to_uppercase()),
                        colors,
                    ))
                    .child(
                        row()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(rems(1.3))
                                    .font_weight(FontWeight::BOLD)
                                    .child(forecast.location.clone()),
                            )
                            .child(visuals::weather_icon(
                                forecast.condition,
                                self.layout.scaled(44.),
                                colors,
                            ))
                            .child(
                                div()
                                    .text_size(rems(1.6))
                                    .text_color(colors.tertiary)
                                    .child(format!("{}°", forecast.current)),
                            ),
                    )
                    .child(row().child(forecast.description.clone()).child(caption(
                        &format!("UPDATED  //  {}", forecast.provider.to_uppercase()),
                        colors,
                    ))),
            )
            .child(
                row().children(forecast.days.iter().enumerate().map(|(i, day)| {
                    card(colors)
                        .id(("forecast", i))
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .px_1()
                        .tooltip(tip(day.description.clone(), colors))
                        .child(caption(&day.weekday, colors))
                        .child(visuals::weather_icon(
                            day.condition,
                            self.layout.scaled(24.),
                            colors,
                        ))
                        .child(div().text_color(colors.primary).child(day.high.clone()))
                        .child(div().text_color(colors.muted).child(day.low.clone()))
                })),
            )
    }
}

pub(super) fn queue_audio(
    model: &Entity<ShellState>,
    mutation: AudioMutation,
    permit: crate::tarragon::ActionPermit,
    cx: &App,
) {
    let state = model.read(cx);
    if !permit.is_current() {
        return;
    }
    if let Err(error) = state.audio_mutation.try_send((permit, mutation)) {
        log::warn!("could not queue audio mutation: {error}");
    } else if let AudioMutation::SetVolume(value) = mutation {
        state.pending_volume.requested(value);
    }
}

fn dismiss(target: crate::state::NotificationIdentity, cx: &App) {
    notification_command(
        cx,
        NotificationCommand::Close {
            target,
            reason: CloseReason::Dismissed,
        },
    );
}

pub(super) fn inhibition(cx: &App) -> Option<(bool, Option<String>)> {
    let (active, remaining) = notices::displayed_inhibition(cx)?;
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

pub(super) fn volume_at(x: Pixels, bounds: Bounds<Pixels>) -> Option<u8> {
    (bounds.size.width > px(0.)).then(|| {
        (100. * (x - bounds.origin.x) / bounds.size.width)
            .round()
            .clamp(0., 100.) as u8
    })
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

pub(super) fn row() -> Div {
    div().flex().items_center().gap_2()
}
fn stack() -> Div {
    div().flex().flex_col().gap_2()
}
pub(super) fn card(colors: Colors) -> Div {
    stack()
        .gap_1()
        .px_3()
        .py_2()
        .rounded_lg()
        .flex_shrink_0()
        .bg(colors.card)
}
pub(super) fn caption(text: &str, colors: Colors) -> Div {
    div()
        .text_color(colors.muted)
        .text_size(rems(0.71))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_uses_the_laid_out_track_and_clamps_at_its_ends() {
        let bounds = Bounds::new(point(px(90.), px(10.)), size(px(200.), px(5.)));
        assert_eq!(volume_at(px(12.), bounds), Some(0));
        assert_eq!(volume_at(px(140.), bounds), Some(25));
        assert_eq!(volume_at(px(300.), bounds), Some(100));
        assert_eq!(volume_at(px(10.), Bounds::default()), None);
    }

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
