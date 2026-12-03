//! One builder per widget. Each returns a themed panel, with an honest empty
//! state when its source has nothing to show.
use gpui::{
    AnyElement, ClickEvent, Div, FontWeight, IntoElement, ObjectFit, Pixels, Role, StyledImage,
    div, img, prelude::*, relative,
};

use super::{
    DesktopData, DesktopHost, EVENT_ROW, Frame, GinkgoNotes, LINE, LYRIC_ACTIVE, LYRIC_DIVIDER,
    LYRIC_FAR, LYRIC_GAP, LYRIC_NEAR, LYRIC_TOP, LyricsFrame, MediaAction, TASK_ROW, TimedLine,
    format, heading, lyrics_block, panel, panel_box,
};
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

/// Read-only: notes are edited in GinkGo, so rows take no clicks.
fn notes<V: DesktopHost>(frame: &Frame<'_, '_, V>, notes: &GinkgoNotes) -> AnyElement {
    let body = match notes {
        GinkgoNotes::Loading => muted(frame, "Loading notes"),
        GinkgoNotes::Unavailable => muted(frame, "GinkGo unavailable"),
        GinkgoNotes::Ready(notes) if notes.is_empty() => muted(frame, "No notes"),
        GinkgoNotes::Ready(notes) => div().flex().flex_col().gap(frame.px(2.)).children(
            notes.iter().take(frame.limits.tasks).map(|title| {
                div()
                    .flex()
                    .items_center()
                    .h(frame.px(TASK_ROW))
                    .px(frame.px(6.))
                    .child(label(frame, 15., title.clone()).flex_1())
            }),
        ),
    };
    panel(frame, "Notes".into(), body).into_any_element()
}

pub(super) fn tasks<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData) -> AnyElement {
    if let Some(state) = data.notes {
        return notes(frame, state);
    }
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
            .child(row(
                "Temp",
                format::fraction(temperature.map(|t| 100. * t / TEMPERATURE_FULL_SCALE)),
                temperature.map_or_else(|| "—".into(), |t| format!("{t:.0} °C")),
            ))
            .child(row("RAM", format::fraction(memory_share), memory))
            .when(data.disks.is_empty(), |d| {
                d.child(row(
                    "Disk",
                    format::fraction(data.disk_percent),
                    format::percent(data.disk_percent),
                ))
            })
            .children(data.disks.iter().map(|(name, percent)| {
                div()
                    .flex()
                    .flex_col()
                    .gap(frame.px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(frame.px(8.))
                            .child(muted(frame, name.clone()).min_w_0())
                            .child(label(frame, 13., format::percent(*percent)).flex_none()),
                    )
                    .child(
                        meter(frame, format::fraction(*percent))
                            .flex_none()
                            .w_full(),
                    )
            }))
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

/// Now Playing; given `lyrics`, they sit above the heading on the same surface
/// so the heading's rule is the one divider between words and transport.
pub(super) fn media<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    data: &DesktopData,
    lyrics: Option<AnyElement>,
) -> AnyElement {
    let Some(track) = data.media else {
        let lifted = lyrics.is_some();
        return panel_box(frame)
            .children(lyrics)
            .child(
                heading(frame, "Now playing".into())
                    .when(lifted, |h| h.mt(frame.px(LYRIC_DIVIDER))),
            )
            .child(muted(frame, "Nothing playing"))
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
    let lifted = lyrics.is_some();
    panel_box(frame)
        .children(lyrics)
        .child(
            heading(frame, format!("Now playing · {}", track.player))
                .when(lifted, |h| h.mt(frame.px(LYRIC_DIVIDER))),
        )
        .child(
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

/// Shown in place of a silent or not-yet-reached cue.
const REST: &str = "♪";

/// Text `offset` lines from the active cue. Before the first cue the active
/// slot sits just ahead of line 0; past the end, just after the last line.
fn lyric_at(lines: &[TimedLine], active: Option<usize>, offset: isize) -> Option<&str> {
    let at = active.map_or(-1, |i| i.min(lines.len()) as isize) + offset;
    let text = usize::try_from(at)
        .ok()
        .and_then(|i| lines.get(i))
        .map(|line| line.text.trim())
        .filter(|text| !text.is_empty());
    match (text, offset) {
        (None, 0) => Some(REST),
        // A rest also marks the outro, just past the last line.
        (None, _) if (0..=lines.len() as isize).contains(&at) => Some(REST),
        (text, _) => text,
    }
}

/// First unsynced line to show so a `rows` window roughly follows playback.
fn plain_start(len: usize, rows: usize, progress: Option<f32>) -> usize {
    let last = len.saturating_sub(rows);
    progress.map_or(0, |p| {
        ((p.clamp(0., 1.) * len as f32) as usize)
            .saturating_sub(rows / 2)
            .min(last)
    })
}

/// The lyric stack alone, unboxed, so it can share a surface with Now Playing.
pub(super) fn lyrics<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    data: &DesktopData,
    lyrics: LyricsFrame,
) -> AnyElement {
    let context = frame.limits.lyrics;
    // Neighbours stay one line tall so the stack packs without padding bands;
    // only the active cue wraps, centred in its fixed two-line slot.
    let line = |path: &str, size: f32, height: f32, text: &str| {
        frame.style(
            path,
            div()
                .text_size(frame.px(size))
                .line_height(frame.px(height))
                .h(frame.px(height))
                .min_w_0()
                .truncate()
                .text_color(frame.colors.muted)
                .child(text.to_owned()),
        )
    };
    match lyrics {
        LyricsFrame::Synced { lines, active } => {
            // Round the row once so two wrapped lines exactly fill the slot.
            let row = frame.px(LYRIC_ACTIVE / 2.);
            let slot = |offset: isize| {
                let text = lyric_at(lines, active, offset).unwrap_or_default();
                // Sung lines recede faster than the ones still to come.
                let fade = |near: f32| if offset < 0 { near * 0.75 } else { near };
                match offset.unsigned_abs() {
                    0 => frame.style(
                        "label.desktop-lyric-active",
                        div()
                            .font_weight(FontWeight::BOLD)
                            .text_size(frame.px(21.))
                            .line_height(row)
                            .max_h(row * 2.)
                            .min_w_0()
                            .whitespace_normal()
                            .line_clamp(2)
                            .text_ellipsis()
                            .text_color(frame.colors.primary)
                            .child(text.to_owned()),
                    ),
                    1 => line("label.desktop-lyric", 15., LYRIC_NEAR, text).opacity(fade(0.95)),
                    _ => line("label.desktop-lyric", 13., LYRIC_FAR, text).opacity(fade(0.7)),
                }
            };
            let context = context as isize;
            // Every row has a fixed height, so the stack's height is constant:
            // a cue change never moves the layout and nothing needs clipping.
            div()
                .flex()
                .flex_col()
                .gap(frame.px(LYRIC_GAP))
                .pt(frame.px(LYRIC_TOP))
                .children((-context..0).map(slot))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .h(row * 2.)
                        .child(slot(0)),
                )
                .children((1..=context).map(slot))
                .into_any_element()
        }
        LyricsFrame::Plain { lines } => {
            let lines: Vec<&str> = lines
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect();
            let row = LYRIC_NEAR;
            let rows = ((lyrics_block(context) - LINE - LYRIC_GAP) / row) as usize;
            let progress = data
                .media_position_us
                .zip(data.media.and_then(|m| m.length_us).filter(|l| *l > 0))
                .map(|(position, length)| position as f32 / length as f32);
            let start = plain_start(lines.len(), rows, progress);
            div()
                .flex()
                .flex_col()
                .gap(frame.px(LYRIC_GAP))
                .h(frame.px(lyrics_block(context)))
                .overflow_hidden()
                .child(muted(frame, "Unsynced lyrics"))
                .child(
                    div().flex().flex_col().children(
                        lines[start..]
                            .iter()
                            .take(rows)
                            .map(|text| line("label.desktop-lyric", 15., row, text)),
                    ),
                )
                .into_any_element()
        }
        LyricsFrame::Instrumental => {
            muted(frame, format!("{REST} Instrumental")).into_any_element()
        }
        LyricsFrame::Loading => muted(frame, "Looking for lyrics…").into_any_element(),
        LyricsFrame::Missing => muted(frame, "No lyrics for this track").into_any_element(),
    }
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

#[cfg(test)]
mod tests {
    use super::{REST, TimedLine, lyric_at, plain_start};

    #[test]
    fn lyric_window_follows_the_active_cue() {
        let lines: Vec<TimedLine> = ["one", "", "three"]
            .iter()
            .enumerate()
            .map(|(i, text)| TimedLine {
                position_us: i as i64 * 1_000_000,
                text: (*text).into(),
            })
            .collect();
        let at = |active, offset| lyric_at(&lines, active, offset);
        // Before the first cue: rest, then the opening lines.
        assert_eq!(at(None, 0), Some(REST));
        assert_eq!(at(None, -1), None);
        assert_eq!(at(None, 1), Some("one"));
        assert_eq!(at(Some(0), 0), Some("one"));
        assert_eq!(at(Some(0), -1), None);
        // A silence cue rests, in the active slot or nearby.
        assert_eq!(at(Some(1), 0), Some(REST));
        assert_eq!(at(Some(0), 1), Some(REST));
        assert_eq!(at(Some(2), 0), Some("three"));
        assert_eq!(at(Some(2), 1), Some(REST));
        assert_eq!(at(Some(2), 2), None);
        // Out-of-range indices clamp to just past the end.
        assert_eq!(at(Some(99), 0), Some(REST));
        assert_eq!(at(Some(99), -1), Some("three"));
        assert_eq!(lyric_at(&[], Some(0), 0), Some(REST));
    }

    #[test]
    fn plain_window_tracks_progress_without_running_off() {
        assert_eq!(plain_start(40, 8, None), 0);
        assert_eq!(plain_start(40, 8, Some(0.)), 0);
        assert_eq!(plain_start(40, 8, Some(0.5)), 16);
        assert_eq!(plain_start(40, 8, Some(1.)), 32);
        assert_eq!(plain_start(5, 8, Some(0.9)), 0);
    }
}
