//! Native desktop widgets drawn on a full-output Bottom layer: a central
//! date/clock framed by weather, tasks, agenda, system, lyrics, now playing
//! and GitHub panels. The host owns the layer, data and timers; this module only
//! lays out what `DesktopData` carries and reports clickable bounds.
mod format;
mod model;
mod panels;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gpui::{
    AnyElement, App, Bounds, Canvas, Context, Div, FontWeight, IntoElement, Pixels, Rgba, Window,
    canvas, div, prelude::*, px, relative,
};

pub(super) use model::{
    AgendaEvent, DesktopData, DesktopHost, DesktopTask, GinkgoNotes, GitHubActivity,
    GitHubSnapshot, LyricsFrame, MediaAction, Shown, TimedLine,
};

use super::{island::Colors, styles};

const ROOT: &str = "box.desktop-widgets";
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
pub(super) struct Limits {
    pub tasks: usize,
    pub events: usize,
    pub activity: usize,
    /// Synced lines shown on each side of the active one.
    pub lyrics: usize,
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
pub(super) const LYRIC_ACTIVE: f32 = 52.;
pub(super) const LYRIC_NEAR: f32 = 20.;
pub(super) const LYRIC_FAR: f32 = LINE;
pub(super) const LYRIC_GAP: f32 = 6.;
/// Air above the first lyric row so it never kisses the surface edge.
pub(super) const LYRIC_TOP: f32 = 4.;
/// Extra air between the lyrics and Now Playing's heading on a shared surface.
pub(super) const LYRIC_DIVIDER: f32 = 6.;

/// Height of the lyric window with `context` lines on each side.
pub(super) fn lyrics_block(context: usize) -> f32 {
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
pub(super) const TASK_ROW: f32 = 28.;
pub(super) const EVENT_ROW: f32 = 38.;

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
pub(super) struct Frame<'a, 'c, V: DesktopHost> {
    pub cx: &'a Context<'c, V>,
    pub colors: Colors,
    /// Type scale relative to a 1080p output.
    pub scale: f32,
    /// Usable width of one panel column.
    pub column: Pixels,
    pub compact: bool,
    pub limits: Limits,
    regions: Rc<RefCell<Vec<Bounds<Pixels>>>>,
}

impl<V: DesktopHost> Frame<'_, '_, V> {
    pub fn px(&self, value: f32) -> Pixels {
        px((value * self.scale).round())
    }

    /// Apply the themed declarations for a class path under the widget root.
    pub fn style<T: Styled>(&self, path: &str, element: T) -> T {
        styles::apply(self.cx, &format!("{ROOT} {path}"), element)
    }

    pub fn text(&self, path: &str, fallback: Rgba) -> Rgba {
        styles::foreground(self.cx, &format!("{ROOT} {path}"), fallback)
    }

    /// Opt the parent's visible bounds into pointer input; the parent must be `relative`.
    pub fn hit_area(&self) -> impl IntoElement + use<V> {
        let regions = self.regions.clone();
        canvas(
            move |bounds, window, _| {
                // Rows clipped or scrolled out of view must stay click-through.
                let visible = bounds.intersect(&window.content_mask().bounds);
                if !visible.is_empty() {
                    regions.borrow_mut().push(visible);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    pub fn app(&self) -> &App {
        self.cx
    }

    /// A panel column: the top group, open space, then the bottom group. When
    /// the content outgrows the output it scrolls, and only then does the
    /// column's visible area take pointer input.
    fn column(&self, id: &'static str, top: Vec<AnyElement>, bottom: Vec<AnyElement>) -> Div {
        let viewport = Rc::new(Cell::new(None::<Bounds<Pixels>>));
        let seen = viewport.clone();
        let regions = self.regions.clone();
        let gap = self.px(GAP);
        let fill = |el: Canvas<()>| el.absolute().top_0().left_0().size_full();
        div()
            .relative()
            .flex_none()
            .w(self.column)
            .h_full()
            .min_h_0()
            .child(fill(canvas(
                move |bounds, _, _| seen.set(Some(bounds)),
                |_, _, _, _| {},
            )))
            .child(
                div()
                    .id(id)
                    .size_full()
                    .overflow_x_hidden()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .justify_between()
                            .gap(gap)
                            .w_full()
                            .min_h_full()
                            .child(div().flex().flex_col().gap(gap).children(top))
                            .child(div().flex().flex_col().gap(gap).children(bottom))
                            .child(fill(canvas(
                                move |content, _, _| {
                                    if let Some(view) = viewport.get()
                                        && content.size.height > view.size.height + px(1.)
                                    {
                                        regions.borrow_mut().push(view);
                                    }
                                },
                                |_, _, _, _| {},
                            ))),
                    ),
            )
    }
}

pub(super) fn render<V: DesktopHost>(
    view: &mut V,
    opacity: f32,
    accept_input: bool,
    window: &mut Window,
    cx: &mut Context<V>,
) -> impl IntoElement {
    let cx: &Context<V> = cx;
    let data = view.data(cx);
    let size = window.viewport_size();
    let (width, height) = (f32::from(size.width), f32::from(size.height));
    let plan = Plan::new(
        width,
        height,
        f32::from(data.reserved_top),
        Content::of(&data),
    );
    let frame = Frame {
        cx,
        colors: Colors::from(styles::palette(cx)),
        scale: plan.scale,
        column: px(plan.column),
        compact: plan.column / plan.scale < 400.,
        limits: plan.limits,
        regions: Rc::default(),
    };
    let shown = data.shown;
    let weather = shown.weather.then(|| panels::weather(&frame, &data));
    let tasks = shown.tasks.then(|| panels::tasks(&frame, &data));
    let agenda = shown.agenda.then(|| panels::agenda(&frame, &data));
    let system = shown.system.then(|| panels::system(&frame, &data));
    let lyrics = data
        .lyrics
        .filter(|_| shown.lyrics)
        .map(|lyrics| panels::lyrics(&frame, &data, lyrics));
    // With Now Playing on, lyrics join its surface; alone they get their own.
    let (lyrics, media) = if shown.now_playing {
        (None, Some(panels::media(&frame, &data, lyrics)))
    } else {
        let boxed = lyrics.map(|l| panel_box(&frame).child(l).into_any_element());
        (boxed, None)
    };
    let github = shown.github.then(|| panels::github(&frame, &data));
    let clock = shown.clock.then(|| clock(&frame, &data, plan.clock));
    let gap = frame.px(GAP);
    let gutter = plan.gutter;
    let group = |panels: Vec<Option<AnyElement>>| panels.into_iter().flatten().collect::<Vec<_>>();

    let clock_area = |grow: bool| {
        clock.map(|clock| {
            div()
                .flex()
                .flex_col()
                .items_center()
                .when(grow, |d| d.flex_1())
                .when(!grow, |d| d.flex_none())
                .pt(data.reserved_top + px(gutter * 0.5))
                .child(clock)
        })
    };
    let body = if plan.columns == Columns::One {
        div()
            .flex()
            .flex_col()
            .gap(gap)
            .size_full()
            .children(clock_area(false))
            .child(div().flex_1().min_h_0().child(frame.column(
                "desktop-all",
                group(vec![weather, agenda, tasks, lyrics, media, system, github]),
                Vec::new(),
            )))
    } else {
        // Both columns always keep their width so toggling a side never moves the clock.
        let left = frame.column(
            "desktop-left",
            group(vec![weather, tasks]),
            group(vec![lyrics, media]),
        );
        let right = frame.column(
            "desktop-right",
            group(vec![agenda, system]),
            group(vec![github]),
        );
        let row = div().flex().flex_row().justify_between();
        if plan.columns == Columns::Three {
            row.size_full()
                .child(left)
                .child(clock_area(true).unwrap_or_else(|| div().flex_1()))
                .child(right)
        } else {
            div()
                .flex()
                .flex_col()
                .gap(gap)
                .size_full()
                .children(clock_area(false))
                .child(row.flex_1().min_h_0().child(left).child(right))
        }
    };

    let regions = frame.regions.clone();
    // Runs after every hit area's prepaint, so the frame's list is complete.
    let commit = canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            V::set_input_regions(
                window,
                if accept_input {
                    regions.take()
                } else {
                    Vec::new()
                },
            )
        },
    )
    .absolute()
    .size_0();
    let root = styles::apply(
        cx,
        ROOT,
        div()
            .relative()
            .size_full()
            .p(px(gutter))
            .line_height(relative(1.25))
            .text_color(frame.colors.text),
    )
    .child(body);
    div().size_full().opacity(opacity).child(root).child(commit)
}

fn clock<V: DesktopHost>(frame: &Frame<'_, '_, V>, data: &DesktopData, size: f32) -> AnyElement {
    let format = |pattern: &str| {
        data.now
            .format(pattern)
            .map(|s| s.to_string())
            .unwrap_or_default()
    };
    frame
        .style(
            "box.desktop-clock-panel",
            div()
                .flex()
                .flex_col()
                .flex_none()
                .items_center()
                .px(frame.px(12.)),
        )
        .child(
            frame.style(
                "label.desktop-date",
                div()
                    .text_size(px(size * 0.16))
                    .line_height(px(size * DATE_LINE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(frame.colors.primary.opacity(0.88))
                    .child(format("%A %-d %B")),
            ),
        )
        .child(
            frame.style(
                "label.desktop-clock",
                div()
                    .text_size(px(size))
                    .line_height(px(size * 1.05))
                    .font_weight(FontWeight::BLACK)
                    .text_color(frame.colors.primary.opacity(0.88))
                    .child(format("%H:%M")),
            ),
        )
        .into_any_element()
}

/// A panel's themed box; unstyled by default so text sits on the wallpaper.
pub(super) fn panel_box<V: DesktopHost>(frame: &Frame<'_, '_, V>) -> Div {
    frame.style(
        "box.desktop-panel",
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(frame.px(10.))
            .px(frame.px(PANEL_INSET_X))
            .py(frame.px(PANEL_INSET_Y))
            .min_w_0()
            .overflow_hidden(),
    )
}

/// A panel's uppercase title over its divider rule.
pub(super) fn heading<V: DesktopHost>(frame: &Frame<'_, '_, V>, title: String) -> Div {
    frame.style(
        "box.desktop-panel label.desktop-heading",
        div()
            .text_size(frame.px(12.))
            .line_height(frame.px(15.))
            .pb(frame.px(6.))
            .border_b_1()
            .border_color(frame.colors.primary.opacity(0.35))
            .font_weight(FontWeight::BOLD)
            .text_color(frame.colors.primary)
            .truncate()
            .child(title.to_uppercase()),
    )
}

pub(super) fn panel<V: DesktopHost>(
    frame: &Frame<'_, '_, V>,
    title: String,
    body: impl IntoElement,
) -> Div {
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
