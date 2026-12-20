//! Render-facing inputs. The desktop layer owner fills `DesktopData` from live
//! sources and redraws when any of them, the minute, or (while media plays)
//! the second changes. Missing data stays `None`/empty: the renderer shows an
//! honest empty state, never placeholder values.
use rune::Pixels;

use crate::state::{HardwareSnapshot, MediaState, SystemInfoState, WeatherState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::rune_shell) struct DesktopTask {
    /// Source line, to find the row again when it is toggled.
    pub index: usize,
    pub title: String,
    pub done: bool,
}

/// Recent GinkGo note titles shown in the Tasks slot, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::rune_shell) enum GinkgoNotes {
    #[default]
    Loading,
    Unavailable,
    Ready(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::rune_shell) struct AgendaEvent {
    pub starts_at: glib::DateTime,
    pub title: String,
}

#[derive(Clone, Debug)]
pub(in crate::rune_shell) struct GitHubSnapshot {
    pub login: String,
    pub public_repos: u64,
    pub followers: u64,
    pub total_contributions: Option<u64>,
    /// Oldest first, Sunday-first days; `None` marks a cell the source didn't report.
    pub weeks: Vec<Vec<Option<u32>>>,
    /// Newest first.
    pub activity: Vec<GitHubActivity>,
    pub fetched_at: Option<glib::DateTime>,
}

#[derive(Clone, Debug)]
pub(in crate::rune_shell) struct GitHubActivity {
    pub repository: String,
    pub description: String,
    pub occurred_at: glib::DateTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::rune_shell) enum MediaAction {
    Previous,
    PlayPause,
    Next,
}

/// Which widgets the user enabled; a disabled widget takes no space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::rune_shell) struct Shown {
    pub clock: bool,
    pub weather: bool,
    pub tasks: bool,
    pub agenda: bool,
    pub system: bool,
    pub now_playing: bool,
    pub github: bool,
    pub lyrics: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::rune_shell) struct TimedLine {
    pub position_us: i64,
    /// Empty for a silence cue.
    pub text: String,
}

/// Lyrics for the current track; the host predicts `active` for `now`.
#[derive(Clone, Copy, Debug)]
pub(in crate::rune_shell) enum LyricsFrame<'a> {
    Synced {
        lines: &'a [TimedLine],
        /// `None` before the first cue or without a playback position.
        active: Option<usize>,
    },
    Plain {
        lines: &'a [String],
    },
    Instrumental,
    Loading,
    Missing,
}

pub(in crate::rune_shell) struct DesktopData<'a> {
    pub shown: Shown,
    /// Local time the frame represents.
    pub now: &'a glib::DateTime,
    /// Surface-local logical height covered by the top island; the clock starts below it.
    pub reserved_top: f32,
    pub weather: Option<&'a WeatherState>,
    pub weather_failed: bool,
    pub tasks: &'a [DesktopTask],
    /// `Some` when GinkGo notes take the Tasks slot.
    pub notes: Option<&'a GinkgoNotes>,
    /// Upcoming events in start order.
    pub agenda: &'a [AgendaEvent],
    pub hardware: &'a HardwareSnapshot,
    pub system_info: Option<&'a SystemInfoState>,
    pub disks: &'a [(String, Option<f64>)],
    pub disk_percent: Option<f64>,
    pub media: Option<&'a MediaState>,
    /// Interpolated playback position for `now`.
    pub media_position_us: Option<i64>,
    pub art: Option<&'a Pixels>,
    pub github: Option<&'a GitHubSnapshot>,
    /// `None` hides the lyrics panel (nothing playing, or locked).
    pub lyrics: Option<LyricsFrame<'a>>,
}
