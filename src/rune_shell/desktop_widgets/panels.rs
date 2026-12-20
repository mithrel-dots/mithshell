//! One builder per widget. Each returns a themed panel, with an honest empty
//! state when its source has nothing to show.
use rune::{
    Align, Cursor, Effect, El, IntoTextStr, Pixels, Shape, SpringPair, SurfaceFit, Transition,
    Vec2, tok::TextStyle,
};

use super::{
    DesktopData, EVENT_ROW, Frame, GinkgoNotes, LINE, LYRIC_ACTIVE, LYRIC_DIVIDER, LYRIC_FAR,
    LYRIC_GAP, LYRIC_NEAR, LYRIC_TOP, LyricsFrame, MediaAction, PANEL, PANEL_INSET_X, TASK_ROW,
    TimedLine, classed, format, heading, line_height, lyrics_block, panel, panel_box,
};
use crate::rune_shell::{
    icons::Icon,
    island::weather_icon,
    kit::Colors,
    styles::{self, Rgba},
};
use crate::state::{MediaState, PlaybackStatus, WeatherState};

/// Meters treat 100 °C as full scale.
const TEMPERATURE_FULL_SCALE: f64 = 100.;
const CONTROL: &str = "box.desktop-widgets button.desktop-control";
const LYRIC: &str = "box.desktop-widgets box.desktop-panel label.desktop-lyric";
const LYRIC_NOW: &str = "box.desktop-widgets box.desktop-panel label.desktop-lyric-active";

fn muted(frame: &Frame, text: impl IntoTextStr) -> El {
    const PATH: &str = "box.desktop-widgets box.desktop-panel label.desktop-muted";
    let size = frame.px(13.);
    classed(PATH, text, size, None, None, frame.colors.muted).truncate()
}

/// Text without a class of its own: only its color and font family come from the panel.
fn label(frame: &Frame, size: f32, text: impl IntoTextStr) -> El {
    label_in(PANEL, frame, size, text)
}

fn label_in(path: &str, frame: &Frame, size: f32, text: impl IntoTextStr) -> El {
    let size = frame.px(size);
    let font = TextStyle {
        size,
        line_height: line_height(size),
        ..styles::font(path, size)
    };
    rune::text(text)
        .font(font)
        .color(styles::foreground(path, frame.colors.text).into())
        .truncate()
}

fn bold(frame: &Frame, size: f32, text: impl IntoTextStr) -> El {
    let size = frame.px(size);
    let font = TextStyle {
        size,
        weight: 700.,
        line_height: line_height(size),
        ..styles::font(PANEL, size)
    };
    label(frame, size, text).font(font)
}

fn accent(frame: &Frame, size: f32, text: impl IntoTextStr) -> El {
    const PATH: &str = "box.desktop-widgets box.desktop-panel label.desktop-accent";
    let color = frame.colors.primary;
    classed(PATH, text, frame.px(size), None, Some(700.), color).truncate()
}

fn meter(frame: &Frame, fraction: f32) -> El {
    const PATH: &str = "box.desktop-widgets progressbar.desktop-meter";
    let height = frame.px(6.);
    let bar = |color: Rgba| rune::el().radius(height / 2.).fill(color.into());
    let trough = bar(frame.colors.outline).h(height);
    let level = bar(frame.colors.primary).h_full().w_frac(fraction);
    styles::apply(PATH, trough).child(styles::apply(
        &format!("{PATH} box.desktop-meter-fill"),
        level,
    ))
}

pub(super) fn weather(frame: &Frame, data: &DesktopData) -> El {
    let Some(state) = data.weather else {
        let text = if data.weather_failed {
            "Weather unavailable"
        } else {
            "Waiting for weather…"
        };
        return panel(frame, "Weather", muted(frame, text));
    };
    panel(
        frame,
        &format!("Weather · {}", state.location),
        rune::col()
            .gap(frame.px(12.))
            .child(current_weather(frame, state))
            .child(forecast(frame, state)),
    )
}

// The island outline is a decorative border. Fog and unknown-condition icons
// use that role as foreground ink and need text contrast over wallpaper.
fn weather_colors(frame: &Frame) -> Colors {
    Colors {
        outline: frame.colors.muted,
        ..frame.colors
    }
}

fn current_weather(frame: &Frame, state: &WeatherState) -> El {
    rune::row()
        .items_center()
        .gap(frame.px(14.))
        .child(accent(frame, 64., format!("{}°", state.current_c)))
        .child(label(frame, 16., state.description.clone()).shrink())
        .child(weather_icon(
            state.condition,
            frame.px(40.),
            weather_colors(frame),
        ))
}

fn forecast(frame: &Frame, state: &WeatherState) -> El {
    let days = state
        .days
        .iter()
        .filter(|day| day.max_c.is_some())
        .take(if frame.compact { 4 } else { 5 });
    rune::row().gap(frame.px(16.)).children(days.map(|day| {
        rune::col()
            .items_center()
            .gap(frame.px(4.))
            .child(muted(frame, day.weekday.clone()))
            .child(weather_icon(
                day.condition,
                frame.px(20.),
                weather_colors(frame),
            ))
            .child(bold(
                frame,
                14.,
                format!("{}°", day.max_c.unwrap_or_default()),
            ))
            .children(day.min_c.map(|min| muted(frame, format!("{min}°"))))
    }))
}

/// Read-only: notes are edited in GinkGo, so rows take no clicks.
fn notes(frame: &Frame, notes: &GinkgoNotes) -> El {
    let body = match notes {
        GinkgoNotes::Loading => muted(frame, "Loading notes"),
        GinkgoNotes::Unavailable => muted(frame, "GinkGo unavailable"),
        GinkgoNotes::Ready(notes) if notes.is_empty() => muted(frame, "No notes"),
        GinkgoNotes::Ready(notes) => {
            rune::col()
                .gap(frame.px(2.))
                .children(notes.iter().take(frame.limits.tasks).map(|title| {
                    rune::row()
                        .items_center()
                        .h(frame.px(TASK_ROW))
                        .px(frame.px(6.))
                        .child(label(frame, 15., title.clone()).grow(1.).min_w(0.))
                }))
        }
    };
    panel(frame, "Notes", body)
}

pub(super) fn tasks(frame: &Frame, data: &DesktopData) -> El {
    if let Some(state) = data.notes {
        return notes(frame, state);
    }
    if data.tasks.is_empty() {
        return panel(frame, "Tasks", muted(frame, "No tasks"));
    }
    let hidden = data.tasks.len().saturating_sub(frame.limits.tasks);
    let highlight = styles::background(&format!("{CONTROL}:hover"), Rgba::default());
    let rows = data.tasks.iter().take(frame.limits.tasks).map(|task| {
        let path = format!(
            "{PANEL} button.desktop-task{}",
            if task.done { ".done" } else { "" }
        );
        let primary = frame.colors.primary.into();
        let ring = frame.px(16.);
        let mut check = rune::el()
            .size(ring, ring)
            // Centred on half a pixel, the circle would lose a row of pixels.
            .mb((frame.px(TASK_ROW) - ring) % 2.)
            .radius(ring / 2.)
            .border(2., primary);
        let mut title = label_in(&path, frame, 15., task.title.clone())
            .grow(1.)
            .min_w(0.);
        if task.done {
            check = check.fill(primary);
            title = title
                .strike(0, task.title.len(), None)
                .color(frame.colors.muted.into());
        }
        let row = rune::row()
            .key(format!("task-{}", task.index))
            .role("checkbox")
            .label(task.title.clone())
            .checked(task.done)
            .items_center()
            .gap(frame.px(12.))
            .h(frame.px(TASK_ROW))
            .px(frame.px(6.))
            .radius(frame.px(8.))
            .cursor(Cursor::Pointer)
            .hover_fill(highlight.into());
        // Echo the row back as it was drawn: the file may have changed since.
        let task = task.clone();
        frame
            .hit(styles::apply(&path, row))
            .on_press(frame.me.on(move |desktop, _| desktop.toggle_task(&task)))
            .child(check)
            .child(title)
    });
    panel(
        frame,
        "Tasks",
        rune::col()
            .gap(frame.px(2.))
            .children(rows)
            .children(more(frame, hidden)),
    )
}

fn more(frame: &Frame, hidden: usize) -> Option<El> {
    (hidden > 0).then(|| muted(frame, format!("+{hidden} more")))
}

pub(super) fn agenda(frame: &Frame, data: &DesktopData) -> El {
    if data.agenda.is_empty() {
        return panel(frame, "Agenda", muted(frame, "Nothing scheduled"));
    }
    let hidden = data.agenda.len().saturating_sub(frame.limits.events);
    let rows = data.agenda.iter().take(frame.limits.events).map(|event| {
        let time = event
            .starts_at
            .format("%H:%M")
            .map(|s| s.to_string())
            .unwrap_or_default();
        rune::row()
            .h(frame.px(EVENT_ROW))
            .gap(frame.px(14.))
            .child(accent(frame, 15., time).w(frame.px(48.)))
            .child(
                rune::col()
                    .grow(1.)
                    .min_w(0.)
                    .child(label(frame, 15., event.title.clone()))
                    .child(muted(frame, format::day_label(data.now, &event.starts_at))),
            )
    });
    panel(
        frame,
        "Agenda",
        rune::col()
            .gap(frame.px(10.))
            .children(rows)
            .children(more(frame, hidden)),
    )
}

pub(super) fn system(frame: &Frame, data: &DesktopData) -> El {
    let hw = data.hardware;
    let (memory_share, memory) = format::memory(hw.memory_used_bytes, hw.memory_total_bytes);
    let temperature = hw.cpu_temperature_celsius.filter(|t| t.is_finite());
    let row = |name: &'static str, fraction: f32, value: String| {
        rune::row()
            .items_center()
            .gap(frame.px(12.))
            .child(muted(frame, name).w(frame.px(48.)))
            .child(meter(frame, fraction).grow(1.))
            .child(label(frame, 13., value).w(frame.px(96.)).align(Align::End))
    };
    let footer = rune::row()
        .justify_between()
        .gap(frame.px(8.))
        .child(
            muted(
                frame,
                format!("↓ {}", format::rate(hw.network_receive_bytes_per_second)),
            )
            .shrink(),
        )
        .child(
            muted(
                frame,
                format!("↑ {}", format::rate(hw.network_transmit_bytes_per_second)),
            )
            .shrink(),
        )
        .children(data.system_info.map(|info| {
            muted(frame, format!("Up {}", format::uptime(info.uptime_seconds))).shrink()
        }));
    let disk = data.disks.is_empty().then(|| {
        row(
            "Disk",
            format::fraction(data.disk_percent),
            format::percent(data.disk_percent),
        )
    });
    let disks = data.disks.iter().map(|(name, percent)| {
        rune::col()
            .gap(frame.px(2.))
            .child(
                rune::row()
                    .items_center()
                    .justify_between()
                    .gap(frame.px(8.))
                    .child(muted(frame, name.clone()).shrink())
                    .child(label(frame, 13., format::percent(*percent))),
            )
            .child(meter(frame, format::fraction(*percent)).w_full())
    });
    panel(
        frame,
        "System",
        rune::col()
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
            .children(disk)
            .children(disks)
            .child(footer),
    )
}

fn control(
    frame: &Frame,
    track: &MediaState,
    action: MediaAction,
    icon: Icon,
    name: &'static str,
    enabled: bool,
) -> El {
    let path = if enabled {
        CONTROL.to_owned()
    } else {
        format!("{CONTROL}:disabled")
    };
    let side = frame.px(32.);
    let color = styles::foreground(&path, frame.colors.text);
    let button = rune::row()
        .role("button")
        .label(name)
        .center()
        .size(side, side)
        .radius(side / 2.);
    let icon = styles::chrome(icon, &path, "", frame.px(18.), color).el();
    if !enabled {
        return styles::apply(&path, button).disabled(true).child(icon);
    }
    let service = track.service.clone();
    frame
        .hit(styles::hover(&path, button))
        .cursor(Cursor::Pointer)
        .on_press(
            frame
                .me
                .on(move |desktop, _| desktop.media_action(action, &service)),
        )
        .child(icon)
}

fn artwork(frame: &Frame, art: Option<&Pixels>) -> El {
    const PATH: &str = "box.desktop-widgets box.desktop-art";
    let side = frame.px(72.);
    let tile = rune::row().size(side, side).radius(frame.px(12.));
    if let Some(pixels) = art {
        return tile.pixels_fit(pixels, SurfaceFit::Fill);
    }
    let color = styles::foreground(PATH, frame.colors.primary);
    styles::apply(PATH, tile.center().fill(frame.colors.raised.into()))
        .child(styles::chrome(Icon::Play, PATH, "", frame.px(28.), color).el())
}

/// Now Playing; given `lyrics`, they sit above the heading on the same surface
/// so the heading's rule is the one divider between words and transport.
pub(super) fn media(frame: &Frame, data: &DesktopData, lyrics: Option<El>) -> El {
    let lift = if lyrics.is_some() {
        frame.px(LYRIC_DIVIDER)
    } else {
        0.
    };
    let panel = panel_box(frame).children(lyrics);
    let Some(track) = data.media else {
        return panel
            .child(heading(frame, "Now playing").mt(lift))
            .child(muted(frame, "Nothing playing"));
    };
    let playing = track.status == PlaybackStatus::Playing;
    let length = track.length_us.filter(|length| *length > 0);
    let progress = data
        .media_position_us
        .zip(length)
        .map(|(position, length)| {
            let fraction = (position as f32 / length as f32).clamp(0., 1.);
            rune::row()
                .items_center()
                .gap(frame.px(8.))
                .child(muted(frame, format::track_time(position)))
                .child(meter(frame, fraction).grow(1.))
                .child(muted(frame, format::track_time(length)))
        });
    let subtitle = [track.artist.as_deref(), track.album.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let controls = rune::row()
        .gap(frame.px(6.))
        .child(control(
            frame,
            track,
            MediaAction::Previous,
            Icon::Previous,
            "Previous",
            track.can_go_previous,
        ))
        .child(control(
            frame,
            track,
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
            track,
            MediaAction::Next,
            Icon::Next,
            "Next",
            track.can_go_next,
        ));
    panel
        .child(heading(frame, &format!("Now playing · {}", track.player)).mt(lift))
        .child(
            rune::row()
                .gap(frame.px(14.))
                .child(artwork(frame, data.art))
                .child(
                    rune::col()
                        .gap(frame.px(4.))
                        .grow(1.)
                        .min_w(0.)
                        .child(bold(frame, 17., track.title.clone()))
                        .children((!subtitle.is_empty()).then(|| muted(frame, subtitle)))
                        .children(progress)
                        .child(controls),
                ),
        )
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

/// One line of the lyric stack, `offset` lines from the active cue.
struct Slot {
    offset: isize,
    y: f32,
    height: f32,
}

/// Every row has a fixed height, so a cue change never moves the layout.
fn slots(frame: &Frame) -> Vec<Slot> {
    let context = frame.limits.lyrics as isize;
    let gap = frame.px(LYRIC_GAP);
    let mut y = frame.px(LYRIC_TOP);
    (-context..=context)
        .map(|offset| {
            let height = match offset.unsigned_abs() {
                // Round the row once so two wrapped lines exactly fill the slot.
                0 => frame.px(LYRIC_ACTIVE / 2.) * 2.,
                1 => frame.px(LYRIC_NEAR),
                _ => frame.px(LYRIC_FAR),
            };
            let slot = Slot { offset, y, height };
            y += height + gap;
            slot
        })
        .collect()
}

/// Type size of the line `offset` lines from the active cue.
fn lyric_size(offset: isize) -> f32 {
    match offset.unsigned_abs() {
        0 => 21.,
        1 => 15.,
        _ => 13.,
    }
}

/// The line at one slot. As the song moves on, a line keeps its element and
/// travels to its next slot while its text fades to that slot's size.
/// Every line is a `row` tall around its slot, so that both texts share its centre.
fn lyric_row(frame: &Frame, slot: &Slot, row: f32, line: isize, text: &str) -> El {
    let size = lyric_size(slot.offset);
    let words = if slot.offset == 0 {
        // Only the active cue wraps, centred in its two-line slot.
        let color = frame.colors.primary;
        let line = Some(row / 2.);
        classed(LYRIC_NOW, text, frame.px(size), line, Some(700.), color).max_lines(2)
    } else {
        lyric_line(frame, size, slot.height, text)
    };
    // Sung lines recede faster than the ones still to come.
    let near = match slot.offset.unsigned_abs() {
        0 => 1.,
        1 => 0.95,
        _ => 0.7,
    };
    let opacity = if slot.offset < 0 { near * 0.75 } else { near };
    let mut words = words.key(size.to_string()).w_full();
    if let Some(spring) = frame.lyric_motion {
        // Start from the size of the slot the line came from, and leave for that of the next one,
        // as far as Rune scales text up.
        const LARGER: f32 = 1.1;
        let (from, to) = match slot.offset {
            ..0 => (LARGER, 13. / 15.),
            0 => (15. / 21., 15. / 21.),
            1.. => (13. / 15., LARGER),
        };
        // The texts trade places while they are the same size: early in a line that grows, late in
        // one that shrinks.
        let effect = |scale| Effect {
            scale,
            anchor: Vec2::new(0., 0.5),
            opacity: 0.,
            small_scale: true,
            opacity_window: if scale < 1. { (0., 0.4) } else { (0.6, 1.) },
            ..Effect::IDENTITY
        };
        words = words.transition(Transition {
            insertion: effect(from),
            removal: effect(to),
            springs: SpringPair::new(spring, spring),
            ..Transition::opacity()
        });
    }
    rune::col()
        .key(line.to_string())
        .absolute(0., slot.y - (row - slot.height) / 2.)
        .w_full()
        .h(row)
        .justify_center()
        .opacity(opacity)
        .child(words)
}

fn lyric_line(frame: &Frame, size: f32, height: f32, text: &str) -> El {
    let color = frame.colors.muted;
    classed(LYRIC, text, frame.px(size), Some(height), None, color)
        .h(height)
        .truncate()
}

/// The lyric stack alone, unboxed, so it can share a surface with Now Playing.
pub(super) fn lyrics(frame: &Frame, data: &DesktopData, lyrics: LyricsFrame) -> El {
    match lyrics {
        LyricsFrame::Synced { lines, active } => {
            let slots = slots(frame);
            let height = slots.last().map_or(0., |slot| slot.y + slot.height);
            let row = slots.iter().map(|slot| slot.height).fold(0., f32::max);
            let first = active.map_or(-1, |index| index.min(lines.len()) as isize);
            let rows = slots.iter().filter_map(|slot| {
                let text = lyric_at(lines, active, slot.offset)?;
                Some(lyric_row(frame, slot, row, first + slot.offset, text))
            });
            let stack = rune::el()
                // Another song's lines never travel into this one's.
                .key(format!("{:p}", lines.as_ptr()))
                .mount_whole()
                .w_full()
                .h(height)
                .children(rows);
            match frame.lyric_motion {
                Some(spring) => stack.animated_changes().motion(spring),
                None => stack,
            }
        }
        LyricsFrame::Plain { lines } => {
            let context = frame.limits.lyrics;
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
            rune::col()
                .gap(frame.px(LYRIC_GAP))
                .h(frame.px(lyrics_block(context)))
                .clip_y()
                .child(muted(frame, "Unsynced lyrics"))
                .child(
                    rune::col().children(
                        lines[start..]
                            .iter()
                            .take(rows)
                            .map(|text| lyric_line(frame, 15., frame.px(row), text)),
                    ),
                )
        }
        LyricsFrame::Instrumental => muted(frame, format!("{REST} Instrumental")),
        LyricsFrame::Loading => muted(frame, "Looking for lyrics…"),
        LyricsFrame::Missing => muted(frame, "No matching lyrics"),
    }
}

pub(super) fn github(frame: &Frame, data: &DesktopData) -> El {
    let Some(hub) = data.github else {
        return panel(frame, "GitHub", muted(frame, "GitHub not connected"));
    };
    let stat = |value: u64, name: &'static str| {
        rune::row()
            .items_baseline()
            .gap(frame.px(6.))
            .child(accent(frame, 20., value.to_string()))
            .child(muted(frame, name).shrink())
    };
    let stats_width = frame.px(150.);
    let stats = rune::col()
        .gap(frame.px(6.))
        .w(stats_width)
        .children(hub.total_contributions.map(|total| {
            rune::col()
                .child(accent(frame, 34., total.to_string()))
                .child(muted(frame, "contributions / year"))
        }))
        .child(stat(hub.public_repos, "repositories"))
        .child(stat(hub.followers, "followers"));
    let heat_width = frame.column - 2. * frame.px(PANEL_INSET_X) - stats_width - frame.px(16.);
    let header = rune::row()
        .gap(frame.px(16.))
        .children((heat_width >= frame.px(80.)).then(|| heatmap(frame, &hub.weeks, heat_width)))
        .child(stats);
    let now = data.now;
    let age = |at| format::age(now.difference(at).as_seconds());
    let activity = hub
        .activity
        .iter()
        .take(frame.limits.activity)
        .map(|event| {
            rune::row()
                .gap(frame.px(10.))
                .child(muted(frame, event.repository.clone()).max_w(frame.px(110.)))
                .child(
                    label(frame, 13., event.description.clone())
                        .grow(1.)
                        .min_w(0.),
                )
                .child(muted(frame, age(&event.occurred_at)))
        });
    let synced = hub.fetched_at.as_ref();
    panel(
        frame,
        &format!("GitHub · @{}", hub.login),
        rune::col()
            .gap(frame.px(10.))
            .child(header)
            .children(activity)
            .children(synced.map(|at| muted(frame, format!("Synced {}", age(at))))),
    )
}

fn heatmap(frame: &Frame, weeks: &[Vec<Option<u32>>], width: f32) -> El {
    let cell = frame.px(10.);
    let step = cell + frame.px(3.);
    let radius = frame.px(2.);
    let fit = (width / step).floor().max(0.) as usize;
    let levels = format::levels(&weeks[weeks.len().saturating_sub(fit)..]);
    let Colors { text, primary, .. } = frame.colors;
    let days = levels.iter().map(Vec::len).max().unwrap_or(0);
    let extent = |cells: usize| (cells as f32 * step - (step - cell)).max(0.);
    let size = [extent(levels.len()), extent(days)];
    let cells: Vec<_> = levels
        .iter()
        .enumerate()
        .flat_map(|(week, days)| {
            let x = week as f32 * step;
            let day = move |(day, level): (usize, &Option<u8>)| (x, day as f32 * step, *level);
            days.iter().enumerate().map(day)
        })
        .collect();
    // Empty cells stay translucent so the grid reads without a backing.
    let empty = text.alpha(0.16).into();
    let missing = cells
        .iter()
        .filter(|(_, _, level)| level.is_none())
        .map(|(x, y, _)| {
            rune::el()
                .absolute(*x, *y)
                .size(cell, cell)
                .radius(radius)
                .border(1., empty)
        });
    rune::el()
        .size(size[0], size[1])
        .a11y_hidden()
        .children(missing)
        .shape_with(move |_, _| {
            let known = cells
                .iter()
                .filter_map(|(x, y, level)| level.map(|level| (*x, *y, level)));
            known.fold(Shape::with_capacity(cells.len()), |shape, (x, y, level)| {
                let color = match level {
                    0 => empty,
                    level => primary.alpha(0.25 + 0.1875 * f32::from(level)).into(),
                };
                shape.rounded_rect([x, y, cell, cell], radius, color)
            })
        })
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
