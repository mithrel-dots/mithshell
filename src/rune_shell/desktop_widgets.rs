//! Desktop widgets drawn on a full-output Bottom layer: a central date/clock
//! framed by weather, tasks, agenda, system, lyrics, now playing and GitHub
//! panels. The host owns the layer, data and timers; this module only lays out
//! what `DesktopData` carries.
mod format;
mod model;
mod panels;

use rune::{Cx, El, IntoTextStr, ScrollSpec, Spring, tok::TextStyle};

pub(super) use model::{
    AgendaEvent, DesktopData, DesktopTask, GinkgoNotes, GitHubActivity, GitHubSnapshot,
    LyricsFrame, MediaAction, Shown, TimedLine,
};

use super::{
    desktop::Desktop,
    kit::Colors,
    styles::{self, Rgba},
    ui::{Me, State},
};

const ROOT: &str = "box.desktop-widgets";
const PANEL: &str = "box.desktop-widgets box.desktop-panel";
/// Default theme; user colors.css can restyle any of these classes. Text sits
/// bare on the wallpaper: panels and the clock have no backing by default.
pub(super) const DEFAULT_CSS: &str = r#"
.desktop-widgets {
    font-family: "Noto Sans", "Adwaita Sans", "Inter", sans-serif;
    color: @ms_on_surface;
}
.desktop-widgets .desktop-heading {
    color: @ms_primary;
    font-weight: 700;
    border-color: alpha(@ms_primary, 0.35);
}
.desktop-widgets .desktop-clock { color: alpha(@ms_primary, 0.88); font-weight: 900; }
.desktop-widgets .desktop-date { color: alpha(@ms_primary, 0.88); font-weight: 600; }
.desktop-widgets .desktop-accent { color: @ms_primary; font-weight: 700; }
.desktop-widgets .desktop-muted { color: @ms_on_surface_variant; }
.desktop-widgets .desktop-meter { background: alpha(@ms_on_surface, 0.16); }
.desktop-widgets .desktop-meter .desktop-meter-fill { background: @ms_primary; }
.desktop-widgets .desktop-control { color: @ms_on_surface; }
.desktop-widgets .desktop-control:hover { background: alpha(@ms_primary, 0.22); }
.desktop-widgets .desktop-control:disabled { opacity: 0.4; }
.desktop-widgets .desktop-art { background: alpha(@ms_primary, 0.22); color: @ms_primary; }
.desktop-widgets .desktop-lyric { color: @ms_on_surface_variant; }
.desktop-widgets .desktop-lyric-active { color: @ms_primary; font-weight: 700; }
"#;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Columns {
    Three,
    Two,
    One,
}

impl Columns {
    fn for_size(width: f32, height: f32) -> Self {
        if width >= 1100. && width >= height * 1.15 {
            Self::Three
        } else if width >= 560. {
            Self::Two
        } else {
            Self::One
        }
    }
}

/// Rows each list widget may show; denser steps trade rows for fit, and
/// outputs too small for any step scroll at full limits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Limits {
    tasks: usize,
    events: usize,
    activity: usize,
    /// Synced lines shown on each side of the active one.
    lyrics: usize,
}

const DENSITY: [Limits; 4] = [
    Limits {
        tasks: 7,
        events: 5,
        activity: 4,
        lyrics: 2,
    },
    Limits {
        tasks: 5,
        events: 4,
        activity: 2,
        lyrics: 2,
    },
    Limits {
        tasks: 4,
        events: 3,
        activity: 1,
        lyrics: 1,
    },
    Limits {
        tasks: 3,
        events: 2,
        activity: 0,
        lyrics: 1,
    },
];

/// What the panels will hold, for height budgeting in 1080p units.
#[derive(Clone, Copy, Default, Debug)]
struct Content {
    shown: Shown,
    weather: bool,
    tasks: usize,
    events: usize,
    disks: usize,
    media: bool,
    /// Lyrics with something to show: true for a line window, false for a status line.
    lyrics: Option<bool>,
    /// Recent activity rows when GitHub has data.
    github: Option<usize>,
}

impl Content {
    fn of(data: &DesktopData) -> Self {
        Self {
            shown: data.shown,
            weather: data.weather.is_some(),
            tasks: match data.notes {
                Some(GinkgoNotes::Ready(notes)) => notes.len(),
                Some(_) => 0,
                None => data.tasks.len(),
            },
            events: data.agenda.len(),
            disks: data.disks.len(),
            media: data.media.is_some(),
            lyrics: data
                .lyrics
                .map(|l| matches!(l, LyricsFrame::Synced { .. } | LyricsFrame::Plain { .. })),
            github: data.github.map(|hub| hub.activity.len()),
        }
    }

    /// Panel heights, matching the fixed row heights in `panels`:
    /// (left: weather, tasks, lyrics, media; right: agenda, system, GitHub).
    fn heights(&self, limits: Limits) -> ([Option<f32>; 4], [Option<f32>; 3]) {
        let rows =
            |n: usize, row: f32, gap: f32| n as f32 * (row + gap) - if n > 0 { gap } else { 0. };
        let list = |n: usize, cap: usize, row: f32, gap: f32| match n {
            0 => EMPTY,
            n => HEAD + rows(n.min(cap), row, gap) + if n > cap { 2. + LINE } else { 0. },
        };
        let s = self.shown;
        let weather = s
            .weather
            .then_some(if self.weather { HEAD + 175. } else { EMPTY });
        let tasks = s
            .tasks
            .then(|| list(self.tasks, limits.tasks, TASK_ROW, 2.));
        let lyrics = self.lyrics.filter(|_| s.lyrics).map(|window| {
            if window {
                lyrics_block(limits.lyrics)
            } else {
                LINE
            }
        });
        let media = s
            .now_playing
            .then_some(if self.media { HEAD + 97. } else { EMPTY });
        // Lyrics share Now Playing's surface: one inner gap instead of insets and GAP.
        let (lyrics, media) = match media {
            Some(media) => (
                None,
                Some(media + lyrics.map_or(0., |l| l + 10. + LYRIC_DIVIDER)),
            ),
            None => (lyrics.map(|l| l + 2. * PANEL_INSET_Y), None),
        };
        let agenda = s
            .agenda
            .then(|| list(self.events, limits.events, EVENT_ROW, 10.));
        let system = s
            .system
            .then_some(HEAD + rows(4 + self.disks.max(1), LINE, 8.) + self.disks as f32 * 8.);
        let github = s.github.then(|| match self.github {
            None => EMPTY,
            Some(n) => HEAD + 121. + 10. + rows(n.min(limits.activity), LINE, 10.) + 10. + LINE,
        });
        ([weather, tasks, lyrics, media], [agenda, system, github])
    }
}

/// Fixed lyric slot heights so a line change never moves the layout.
/// The active slot holds two wrapped lines; neighbours are single lines.
const LYRIC_ACTIVE: f32 = 52.;
const LYRIC_NEAR: f32 = 20.;
const LYRIC_FAR: f32 = LINE;
const LYRIC_GAP: f32 = 6.;
/// Air above the first lyric row so it never kisses the surface edge.
const LYRIC_TOP: f32 = 4.;
/// Extra air between the lyrics and Now Playing's heading on a shared surface.
const LYRIC_DIVIDER: f32 = 6.;

/// Height of the lyric window with `context` lines on each side.
fn lyrics_block(context: usize) -> f32 {
    let side = |d: usize| match d {
        1 => LYRIC_NEAR,
        _ => LYRIC_FAR,
    };
    LYRIC_TOP + LYRIC_ACTIVE + 2. * (1..=context).map(|d| side(d) + LYRIC_GAP).sum::<f32>()
}

/// Stacked height of the shown panels.
fn stacked(panels: &[Option<f32>]) -> f32 {
    let shown: Vec<f32> = panels.iter().flatten().copied().collect();
    shown.iter().sum::<f32>() + GAP * shown.len().saturating_sub(1) as f32
}

/// Date line height relative to the clock size.
const DATE_LINE: f32 = 0.22;
const PANEL_INSET_X: f32 = 8.;
const PANEL_INSET_Y: f32 = 4.;
const HEAD: f32 = 32. + 2. * PANEL_INSET_Y;
const LINE: f32 = 17.;
const EMPTY: f32 = HEAD + LINE;
const GAP: f32 = 28.;
const TASK_ROW: f32 = 28.;
const EVENT_ROW: f32 = 38.;

/// Output geometry: grouping, type scale and row limits for one frame.
#[derive(Clone, Copy, Debug)]
struct Plan {
    columns: Columns,
    scale: f32,
    gutter: f32,
    column: f32,
    clock: f32,
    limits: Limits,
    /// The chosen limits fit without scrolling; rendering measures instead.
    #[cfg_attr(not(test), allow(dead_code))]
    fits: bool,
}

impl Plan {
    fn new(width: f32, height: f32, reserved_top: f32, content: Content) -> Self {
        let columns = Columns::for_size(width, height);
        let scale = (width / 1920.).min(height / 1080.).clamp(0.75, 2.);
        let gutter = (width * 0.018).clamp(16., 40.);
        let (column, clock) = match columns {
            Columns::Three => (
                (width * 0.24).clamp(300., 480. * scale),
                (width * 0.11).min(height * 0.16),
            ),
            Columns::Two => ((width - 3. * gutter) / 2., (width * 0.2).min(height * 0.14)),
            Columns::One => (width - 2. * gutter, (width * 0.22).min(height * 0.12)),
        };
        let clock = clock.clamp(64., 360.);
        let clock_block = match (columns, content.shown.clock) {
            (Columns::Three, _) | (_, false) => 0.,
            _ => reserved_top + gutter * 0.5 + clock * (DATE_LINE + 1.05) + GAP * scale,
        };
        let budget = (height - 2. * gutter - clock_block) / scale;
        let fit = |limits: Limits| {
            let (left, right) = content.heights(limits);
            match columns {
                Columns::One => stacked(&[&left[..], &right[..]].concat()) <= budget,
                _ => stacked(&left).max(stacked(&right)) <= budget,
            }
        };
        let found = DENSITY.into_iter().find(|&limits| fit(limits));
        Self {
            columns,
            scale,
            gutter,
            column,
            clock,
            // Once a column scrolls, trimming rows only hides reachable tasks.
            limits: found.unwrap_or(DENSITY[0]),
            fits: found.is_some(),
        }
    }
}

/// Shared per-frame drawing state.
struct Frame<'a> {
    me: &'a Me<Desktop>,
    colors: Colors,
    /// Type scale relative to a 1080p output.
    scale: f32,
    /// Usable width of one panel column.
    column: f32,
    compact: bool,
    limits: Limits,
    /// How lyric lines move to the next cue; `None` when animations are off.
    lyric_motion: Option<Spring>,
    accept_input: bool,
}

impl Frame<'_> {
    fn px(&self, value: f32) -> f32 {
        (value * self.scale).round()
    }

    /// Opt the element's visible bounds into pointer input. Everything else stays click-through.
    fn hit(&self, el: El) -> El {
        if self.accept_input { el.hit() } else { el }
    }

    /// A panel column: the top group, open space, then the bottom group. When
    /// the content outgrows the output it scrolls, and only then does the
    /// column's visible area take pointer input.
    fn column(&self, cx: &Cx<State>, key: &str, top: Vec<El>, bottom: Vec<El>) -> El {
        let gap = self.px(GAP);
        let group = |panels| rune::col().w_full().gap(gap).children(panels);
        let content_key = format!("{key}-content");
        let height = |key| cx.layout_size(key).map(|[_, height]| height);
        let overflows = height(&content_key)
            .zip(height(key))
            .is_some_and(|(content, view)| content > view + 1.);
        let column = rune::col()
            .key(key.to_owned())
            .w(self.column)
            .h_full()
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .child(
                rune::col()
                    .key(content_key)
                    .w_full()
                    .min_h_frac(1.)
                    .justify_between()
                    .gap(gap)
                    .child(group(top))
                    .child(group(bottom)),
            );
        if overflows { self.hit(column) } else { column }
    }
}

/// Text lines are 1.25 em high here, unlike in the rest of the shell. Halves round down: the
/// panel heights in `Content` count on it.
fn line_height(size: f32) -> f32 {
    (size * 1.25 - 0.5).ceil()
}

/// Text with the color and font of its own class. Without a `line` height or `weight` it takes
/// the usual ones.
fn classed(
    path: &str,
    content: impl IntoTextStr,
    size: f32,
    line: Option<f32>,
    weight: Option<f32>,
    color: Rgba,
) -> El {
    let weight = weight.unwrap_or_else(|| styles::font(path, size).weight);
    let font = styles::label_font(path, size, weight);
    styles::label(path, content, size, weight, color).font(TextStyle {
        line_height: line.unwrap_or_else(|| line_height(font.size)),
        ..font
    })
}

pub(super) fn render(
    me: &Me<Desktop>,
    data: &DesktopData,
    lyric_motion: Option<Spring>,
    accept_input: bool,
    cx: &Cx<State>,
) -> El {
    let (width, height) = cx.window_size();
    let plan = Plan::new(width, height, data.reserved_top, Content::of(data));
    let frame = Frame {
        me,
        colors: Colors::from(&*styles::palette()),
        scale: plan.scale,
        column: plan.column,
        compact: plan.column / plan.scale < 400.,
        limits: plan.limits,
        lyric_motion,
        accept_input,
    };
    let shown = data.shown;
    let weather = shown.weather.then(|| panels::weather(&frame, data));
    let tasks = shown.tasks.then(|| panels::tasks(&frame, data));
    let agenda = shown.agenda.then(|| panels::agenda(&frame, data));
    let system = shown.system.then(|| panels::system(&frame, data));
    let lyrics = data
        .lyrics
        .filter(|_| shown.lyrics)
        .map(|lyrics| panels::lyrics(&frame, data, lyrics));
    // With Now Playing on, lyrics join its surface; alone they get their own.
    let (lyrics, media) = if shown.now_playing {
        (None, Some(panels::media(&frame, data, lyrics)))
    } else {
        (lyrics.map(|lyrics| panel_box(&frame).child(lyrics)), None)
    };
    let github = shown.github.then(|| panels::github(&frame, data));
    let gap = frame.px(GAP);
    let gutter = plan.gutter;
    let group = |panels: Vec<Option<El>>| panels.into_iter().flatten().collect::<Vec<_>>();

    let clock = shown.clock.then(|| {
        rune::col()
            .items_center()
            .pt(data.reserved_top + gutter * 0.5)
            .child(clock(&frame, data, plan.clock))
    });
    let body = if plan.columns == Columns::One {
        let panels = group(vec![weather, agenda, tasks, lyrics, media, system, github]);
        rune::col()
            .gap(gap)
            .children(clock)
            .child(frame.column(cx, "desktop-all", panels, Vec::new()).grow(1.))
    } else {
        // Both columns always keep their width so toggling a side never moves the clock.
        let left = frame.column(
            cx,
            "desktop-left",
            group(vec![weather, tasks]),
            group(vec![lyrics, media]),
        );
        let right = frame.column(
            cx,
            "desktop-right",
            group(vec![agenda, system]),
            group(vec![github]),
        );
        if plan.columns == Columns::Three {
            rune::row()
                .child(left)
                .child(clock.unwrap_or_else(rune::el).grow(1.))
                .child(right)
        } else {
            rune::col().gap(gap).children(clock).child(
                rune::row()
                    .grow(1.)
                    .min_h(0.)
                    .justify_between()
                    .child(left)
                    .child(right),
            )
        }
    };
    styles::apply(ROOT, rune::el().w_full().h_full().padding(gutter)).child(body.w_full().h_full())
}

fn clock(frame: &Frame, data: &DesktopData, size: f32) -> El {
    const CLOCK: &str = "box.desktop-widgets box.desktop-clock-panel";
    let line = |class: &str, pattern: &str, size: f32, height: f32, weight: f32| {
        let text = data.now.format(pattern).map(|s| s.to_string());
        classed(
            &format!("{CLOCK} label.{class}"),
            text.unwrap_or_default(),
            size,
            Some(height),
            Some(weight),
            frame.colors.primary.alpha(0.88),
        )
    };
    styles::apply(CLOCK, rune::col().items_center().px(frame.px(12.)))
        .child(line(
            "desktop-date",
            "%A %-d %B",
            size * 0.16,
            size * DATE_LINE,
            600.,
        ))
        .child(line("desktop-clock", "%H:%M", size, size * 1.05, 900.))
}

/// A panel's themed box; unstyled by default so text sits on the wallpaper.
fn panel_box(frame: &Frame) -> El {
    styles::apply(
        PANEL,
        rune::col()
            .w_full()
            .gap(frame.px(10.))
            .px(frame.px(PANEL_INSET_X))
            .py(frame.px(PANEL_INSET_Y))
            .clip_x(),
    )
}

/// A panel's uppercase title over its divider rule.
fn heading(frame: &Frame, title: &str) -> El {
    let el = classed(
        "box.desktop-widgets box.desktop-panel label.desktop-heading",
        title.to_uppercase(),
        frame.px(12.),
        Some(frame.px(15.)),
        Some(700.),
        frame.colors.primary,
    );
    let rule = el.vis.border();
    el.truncate()
        .pb(frame.px(6.))
        .border_sides([0., 0., 1., 0.], rule)
        .border_layout()
}

fn panel(frame: &Frame, title: &str, body: El) -> El {
    panel_box(frame).child(heading(frame, title)).child(body)
}

#[cfg(test)]
mod tests {
    use super::{Columns, Content, DENSITY, GAP, Plan, Shown};

    const ALL: Shown = Shown {
        clock: true,
        weather: true,
        tasks: true,
        agenda: true,
        system: true,
        now_playing: true,
        github: true,
        lyrics: true,
    };

    /// Every panel populated past its row cap.
    fn crowded() -> Content {
        Content {
            shown: ALL,
            weather: true,
            tasks: 12,
            events: 9,
            disks: 2,
            media: true,
            lyrics: Some(true),
            github: Some(10),
        }
    }

    #[test]
    fn layout_breakpoints() {
        assert_eq!(Columns::for_size(2560., 1440.), Columns::Three);
        assert_eq!(Columns::for_size(1280., 720.), Columns::Three);
        assert_eq!(Columns::for_size(1024., 768.), Columns::Two);
        assert_eq!(Columns::for_size(1080., 1920.), Columns::Two);
        assert_eq!(Columns::for_size(700., 950.), Columns::Two);
        assert_eq!(Columns::for_size(480., 800.), Columns::One);
    }

    #[test]
    fn all_widgets_fit_common_outputs() {
        for (width, height) in [
            (3840., 2160.),
            (2560., 1440.),
            (1920., 1080.),
            (1366., 768.),
            (1280., 720.),
            (1080., 1920.),
            (700., 950.),
        ] {
            let plan = Plan::new(width, height, 40., crowded());
            assert!(plan.fits, "{width}x{height} overflows: {plan:?}");
        }
        // Roomy outputs keep the full row caps.
        assert_eq!(Plan::new(1920., 1080., 40., crowded()).limits, DENSITY[0]);
        assert_eq!(Plan::new(700., 950., 40., crowded()).columns, Columns::Two);
    }

    #[test]
    fn short_outputs_trade_rows_and_tiny_ones_scroll() {
        let plan = Plan::new(360., 640., 40., crowded());
        assert_eq!(plan.columns, Columns::One);
        assert!(!plan.fits);
        assert_eq!(plan.limits, DENSITY[0]);
        let squeezed = Plan::new(1280., 600., 40., crowded());
        assert!(squeezed.fits && squeezed.limits != DENSITY[0]);
        let sparse = Content {
            shown: Shown {
                tasks: true,
                clock: true,
                ..Default::default()
            },
            tasks: 3,
            ..Default::default()
        };
        assert!(Plan::new(360., 640., 40., sparse).fits);
        // Lyrics stand alone without Now Playing.
        let solo = Content {
            shown: Shown {
                lyrics: true,
                ..Default::default()
            },
            lyrics: Some(true),
            ..Default::default()
        };
        assert!(solo.heights(DENSITY[0]).0[2].is_some());
        assert!(Plan::new(1080., 1920., 40., solo).fits);
        // With Now Playing they become one surface, tighter than two panels.
        let both = Content {
            shown: Shown {
                now_playing: true,
                ..solo.shown
            },
            media: true,
            ..solo
        };
        let (left, _) = both.heights(DENSITY[0]);
        let media_only = Content {
            lyrics: None,
            ..both
        };
        assert_eq!(left[2], None);
        assert!(
            left[3].unwrap()
                < solo.heights(DENSITY[0]).0[2].unwrap()
                    + GAP
                    + media_only.heights(DENSITY[0]).0[3].unwrap()
        );
    }
}
