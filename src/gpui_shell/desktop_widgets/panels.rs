//! One builder per widget. Each returns a themed panel, with an honest empty
//! state when its source has nothing to show.
use gpui::{
    AnyElement, ClickEvent, Div, FontWeight, IntoElement, ObjectFit, Pixels, Role, StyledImage,
    div, img, prelude::*, relative,
};

use super::{DesktopData, DesktopHost, EVENT_ROW, Frame, MediaAction, TASK_ROW, format, panel};
use crate::gpui_shell::{
    icons,
    island::{Colors, weather_icon},
    styles,
};
use crate::{
    icon::Icon,
    state::{PlaybackStatus, WeatherState},
};

/// Meters treat 100 °C as full scale.
const TEMPERATURE_FULL_SCALE: f64 = 100.;

fn muted<V: DesktopHost>(frame: &Frame<'_, '_, V>, text: impl Into<gpui::SharedString>) -> Div {
    frame.style(
        "label.desktop-muted",
        div()
            .text_size(frame.px(13.))
            .text_color(frame.colors.muted)
            .truncate()
            .child(text.into()),
    )
}

fn label<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    size: f32,
    text: impl Into<gpui::SharedString>,
) -> Div {
    div()
        .text_size(frame.px(size))
        .min_w_0()
        .truncate()
        .child(text.into())
}

fn accent<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    size: f32,
    text: impl Into<gpui::SharedString>,
) -> Div {
    frame.style(
        "label.desktop-accent",
        label(frame, size, text)
            .font_weight(FontWeight::BOLD)
            .text_color(frame.colors.primary),
    )
}

fn meter<V: DesktopHost>(frame: &Frame<'_, '_, V>, fraction: f32) -> Div {
    frame
        .style(
            "progressbar.desktop-meter",
            div()
                .h(frame.px(6.))
                .flex_1()
                .rounded_full()
                .bg(frame.colors.outline)
                .overflow_hidden(),
        )
        .child(
            frame.style(
                "progressbar.desktop-meter box.desktop-meter-fill",
                div()
                    .h_full()
                    .w(relative(fraction))
                    .rounded_full()
                    .bg(frame.colors.primary),
            ),
        )
}

pub(super) fn weather<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    let Some(state) = data.weather else {
        let text = if data.weather_failed {
            "Weather unavailable"
        } else {
            "Waiting for weather…"
        };
        return panel(frame, "Weather".into(), muted(frame, text)).into_any_element();
    };
    panel(
        frame,
        format!("Weather · {}", state.location),
        div()
            .flex()
            .flex_col()
            .gap(frame.px(12.))
            .child(current_weather(frame, state))
            .child(forecast(frame, state)),
    )
    .into_any_element()
}

// The island outline is a decorative border. Fog and unknown-condition icons
// use that role as foreground ink and need text contrast over wallpaper.
fn weather_colors<V: DesktopHost>(frame: &Frame<'_, '_, V>) -> Colors {
    Colors {
        outline: frame.colors.muted,
        ..frame.colors
    }
}

fn current_weather<V: DesktopHost>(frame: &Frame<'_, '_, V>, state: &WeatherState) -> Div {
    div()
        .flex()
        .items_center()
        .gap(frame.px(14.))
        .child(accent(frame, 64., format!("{}°", state.current_c)).flex_none())
        .child(label(frame, 16., state.description.clone()))
        .child(weather_icon(
            state.condition,
            frame.px(40.),
            weather_colors(frame),
        ))
}

fn forecast<V: DesktopHost>(frame: &Frame<'_, '_, V>, state: &WeatherState) -> Div {
    let days = state
        .days
        .iter()
        .filter(|day| day.max_c.is_some())
        .take(if frame.compact { 4 } else { 5 });
    div().flex().gap(frame.px(16.)).children(days.map(|day| {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(frame.px(4.))
            .child(muted(frame, day.weekday.clone()))
            .child(weather_icon(
                day.condition,
                frame.px(20.),
                weather_colors(frame),
            ))
            .child(
                label(frame, 14., format!("{}°", day.max_c.unwrap_or_default()))
                    .font_weight(FontWeight::BOLD),
            )
            .children(day.min_c.map(|min| muted(frame, format!("{min}°"))))
    }))
}

pub(super) fn tasks<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    if data.tasks.is_empty() {
        return panel(frame, "Tasks".into(), muted(frame, "No tasks")).into_any_element();
    }
    let hidden = data.tasks.len().saturating_sub(frame.limits.tasks);
    let rows = data.tasks.iter().take(frame.limits.tasks).map(|task| {
        let index = task.index;
        let ring = frame.px(16.);
        let check = div()
            .flex_none()
            .size(ring)
            .rounded_full()
            .border_2()
            .border_color(frame.colors.primary)
            .when(task.done, |d| d.bg(frame.colors.primary));
        let title = label(frame, 15., task.title.clone()).flex_1();
        let title = if task.done {
            title.line_through().text_color(frame.colors.muted)
        } else {
            title
        };
        frame
            .style(
                &format!(
                    "button.desktop-task{}",
                    if task.done { ".done" } else { "" }
                ),
                div()
                    .id(("desktop-task", index))
                    .role(Role::CheckBox)
                    .aria_label(task.title.clone())
                    .relative()
                    .flex()
                    .items_center()
                    .gap(frame.px(12.))
                    .h(frame.px(TASK_ROW))
                    .px(frame.px(6.))
                    .rounded(frame.px(8.))
                    .cursor_pointer()
                    .hover(|s| frame.style("button.desktop-control:hover", s)),
            )
            .on_click(
                frame
                    .cx
                    .listener(move |view: &mut V, _: &ClickEvent, _, cx| {
                        view.toggle_task(index, cx);
                    }),
            )
            .child(check)
            .child(title)
            .child(frame.hit_area())
    });
    panel(
        frame,
        "Tasks".into(),
        div()
            .flex()
            .flex_col()
            .gap(frame.px(2.))
            .children(rows)
            .when(hidden > 0, |d| {
                d.child(muted(frame, format!("+{hidden} more")))
            }),
    )
    .into_any_element()
}

pub(super) fn agenda<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    if data.agenda.is_empty() {
        return panel(frame, "Agenda".into(), muted(frame, "Nothing scheduled")).into_any_element();
    }
    let hidden = data.agenda.len().saturating_sub(frame.limits.events);
    let rows = data.agenda.iter().take(frame.limits.events).map(|event| {
        let time = event
            .starts_at
            .format("%H:%M")
            .map(|s| s.to_string())
            .unwrap_or_default();
        div()
            .flex()
            .h(frame.px(EVENT_ROW))
            .gap(frame.px(14.))
            .child(accent(frame, 15., time).flex_none().w(frame.px(48.)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(label(frame, 15., event.title.clone()))
                    .child(muted(frame, format::day_label(data.now, &event.starts_at))),
            )
    });
    panel(
        frame,
        "Agenda".into(),
        div()
            .flex()
            .flex_col()
            .gap(frame.px(10.))
            .children(rows)
            .when(hidden > 0, |d| {
                d.child(muted(frame, format!("+{hidden} more")))
            }),
    )
    .into_any_element()
}

pub(super) fn system<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    let hw = data.hardware;
    let (memory_share, memory) = format::memory(hw.memory_used_bytes, hw.memory_total_bytes);
    let temperature = hw.cpu_temperature_celsius.filter(|t| t.is_finite());
    let row = |name: &'static str, fraction: f32, value: String| {
        div()
            .flex()
            .items_center()
            .gap(frame.px(12.))
            .child(muted(frame, name).flex_none().w(frame.px(48.)))
            .child(meter(frame, fraction))
            .child(
                label(frame, 13., value)
                    .flex_none()
                    .w(frame.px(96.))
                    .text_right(),
            )
    };
    let footer = div()
        .flex()
        .justify_between()
        .gap(frame.px(8.))
        .child(muted(
            frame,
            format!("↓ {}", format::rate(hw.network_receive_bytes_per_second)),
        ))
        .child(muted(
            frame,
            format!("↑ {}", format::rate(hw.network_transmit_bytes_per_second)),
        ))
        .children(
            data.system_info
                .map(|info| muted(frame, format!("Up {}", format::uptime(info.uptime_seconds)))),
        );
    panel(
        frame,
        "System".into(),
        div()
            .flex()
            .flex_col()
            .gap(frame.px(8.))
            .child(row(
                "CPU",
                format::fraction(hw.cpu_percent),
                format::percent(hw.cpu_percent),
            ))
            .child(row("RAM", format::fraction(memory_share), memory))
            .child(row(
                "Disk",
                format::fraction(data.disk_percent),
                format::percent(data.disk_percent),
            ))
            .child(row(
                "Temp",
                format::fraction(temperature.map(|t| 100. * t / TEMPERATURE_FULL_SCALE)),
                temperature.map_or_else(|| "—".into(), |t| format!("{t:.0} °C")),
            ))
            .child(footer),
    )
    .into_any_element()
}

fn control<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    action: MediaAction,
    icon: Icon,
    name: &'static str,
    enabled: bool,
) -> AnyElement {
    let path = format!(
        "button.desktop-control{}",
        if enabled { "" } else { ":disabled" }
    );
    let side = frame.px(32.);
    let (style, size, color) = styles::icon_paint(
        frame.app(),
        &format!("{ROOT_PATH} {path} image"),
        frame.px(18.),
        frame.text(&path, frame.colors.text),
    );
    let button = frame
        .style(
            &path,
            div()
                .id(name)
                .role(Role::Button)
                .aria_label(name)
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(side)
                .rounded_full(),
        )
        .child(icons::chrome(icon, style, size, color));
    if !enabled {
        return button.into_any_element();
    }
    button
        .cursor_pointer()
        .hover(|s| frame.style("button.desktop-control:hover", s))
        .on_click(
            frame
                .cx
                .listener(move |view: &mut V, _: &ClickEvent, _, cx| {
                    view.media_action(action, cx);
                }),
        )
        .child(frame.hit_area())
        .into_any_element()
}

const ROOT_PATH: &str = super::ROOT;

pub(super) fn media<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    let Some(track) = data.media else {
        return panel(frame, "Now playing".into(), muted(frame, "Nothing playing"))
            .into_any_element();
    };
    let art_side = frame.px(72.);
    let art = match data.art.clone() {
        Some(image) => img(image)
            .size(art_side)
            .rounded(frame.px(12.))
            .object_fit(ObjectFit::Cover)
            .into_any_element(),
        None => frame
            .style(
                "box.desktop-art",
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(art_side)
                    .rounded(frame.px(12.))
                    .bg(frame.colors.raised),
            )
            .child(icons::chrome(
                Icon::Play,
                styles::icon_paint(
                    frame.app(),
                    &format!("{ROOT_PATH} box.desktop-art image"),
                    frame.px(28.),
                    frame.colors.primary,
                )
                .0,
                frame.px(28.),
                frame.text("box.desktop-art", frame.colors.primary),
            ))
            .into_any_element(),
    };
    let playing = track.status == PlaybackStatus::Playing;
    let progress = match (data.media_position_us, track.length_us.filter(|l| *l > 0)) {
        (Some(position), Some(length)) => Some(
            div()
                .flex()
                .items_center()
                .gap(frame.px(8.))
                .child(muted(frame, format::track_time(position)).flex_none())
                .child(meter(
                    frame,
                    (position as f32 / length as f32).clamp(0., 1.),
                ))
                .child(muted(frame, format::track_time(length)).flex_none()),
        ),
        _ => None,
    };
    let subtitle = [track.artist.as_deref(), track.album.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let controls = div()
        .flex()
        .gap(frame.px(6.))
        .child(control(
            frame,
            MediaAction::Previous,
            Icon::Previous,
            "Previous",
            track.can_go_previous,
        ))
        .child(control(
            frame,
            MediaAction::PlayPause,
            if playing { Icon::Pause } else { Icon::Play },
            if playing { "Pause" } else { "Play" },
            if playing {
                track.can_pause
            } else {
                track.can_play
            },
        ))
        .child(control(
            frame,
            MediaAction::Next,
            Icon::Next,
            "Next",
            track.can_go_next,
        ));
    panel(
        frame,
        format!("Now playing · {}", track.player),
        div().flex().gap(frame.px(14.)).child(art).child(
            div()
                .flex()
                .flex_col()
                .gap(frame.px(4.))
                .flex_1()
                .min_w_0()
                .child(label(frame, 17., track.title.clone()).font_weight(FontWeight::BOLD))
                .when(!subtitle.is_empty(), |d| d.child(muted(frame, subtitle)))
                .children(progress)
                .child(controls),
        ),
    )
    .into_any_element()
}

pub(super) fn github<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    let Some(hub) = data.github else {
        return panel(frame, "GitHub".into(), muted(frame, "GitHub not connected"))
            .into_any_element();
    };
    let stat = |value: u64, name: &'static str| {
        div()
            .flex()
            .items_baseline()
            .gap(frame.px(6.))
            .child(accent(frame, 20., value.to_string()).flex_none())
            .child(muted(frame, name))
    };
    let stats_width = frame.px(150.);
    let stats = div()
        .flex()
        .flex_col()
        .gap(frame.px(6.))
        .w(stats_width)
        .flex_none()
        .children(hub.total_contributions.map(|total| {
            div()
                .flex()
                .flex_col()
                .child(accent(frame, 34., total.to_string()))
                .child(muted(frame, "contributions / year"))
        }))
        .child(stat(hub.public_repos, "repositories"))
        .child(stat(hub.followers, "followers"));
    let heat_width =
        frame.column - 2. * frame.px(super::PANEL_INSET_X) - stats_width - frame.px(16.);
    let header = div()
        .flex()
        .gap(frame.px(16.))
        .when(heat_width >= frame.px(80.), |d| {
            d.child(heatmap(frame, &hub.weeks, heat_width))
        })
        .child(stats);
    let now = data.now;
    let activity = hub
        .activity
        .iter()
        .take(frame.limits.activity)
        .map(|event| {
            div()
                .flex()
                .gap(frame.px(10.))
                .child(
                    muted(frame, event.repository.clone())
                        .flex_none()
                        .max_w(frame.px(110.)),
                )
                .child(label(frame, 13., event.description.clone()).flex_1())
                .child(
                    muted(
                        frame,
                        format::age(now.difference(&event.occurred_at).as_seconds()),
                    )
                    .flex_none(),
                )
        });
    panel(
        frame,
        format!("GitHub · @{}", hub.login),
        div()
            .flex()
            .flex_col()
            .gap(frame.px(10.))
            .child(header)
            .children(activity)
            .children(hub.fetched_at.as_ref().map(|at| {
                muted(
                    frame,
                    format!("Synced {}", format::age(now.difference(at).as_seconds())),
                )
            })),
    )
    .into_any_element()
}

fn heatmap<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    weeks: &[Vec<Option<u32>>],
    width: Pixels,
) -> Div {
    let cell = frame.px(10.);
    let gap = frame.px(3.);
    let fit = (f32::from(width) / f32::from(cell + gap)).floor().max(0.) as usize;
    let levels = format::levels(&weeks[weeks.len().saturating_sub(fit)..]);
    let colors = frame.colors;
    div()
        .flex()
        .gap(gap)
        .children(levels.into_iter().map(|week| {
            div()
                .flex()
                .flex_col()
                .gap(gap)
                .children(week.into_iter().map(|level| {
                    let base = div().size(cell).rounded(frame.px(2.));
                    match level {
                        // Empty cells stay translucent so the grid reads without a backing.
                        None => base.border_1().border_color(colors.text.opacity(0.16)),
                        Some(0) => base.bg(colors.text.opacity(0.16)),
                        Some(level) => {
                            base.bg(colors.primary.opacity(0.25 + 0.1875 * f32::from(level)))
                        }
                    }
                }))
        }))
}
