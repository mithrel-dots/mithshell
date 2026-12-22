//! Only the data painted by the current page participates in invalidation.

use gpui::{Rgba, rgb};

use super::{ShellState, Tab, presentation::OsdFace, transition::Stage};
use crate::{
    media::VisualizerLevels,
    state::{
        AudioState, BatteryState, HardwareSnapshot, HyprlandSnapshot, MediaState, Notification,
        NotificationAction, NotificationIdentity, Palette, PhoneState, PlaybackStatus, TrayItem,
        Urgency, WeatherCondition, WeatherDay, WeatherState,
    },
};

#[derive(Clone, Copy, PartialEq)]
pub(in crate::gpui_shell) struct Colors {
    pub surface: Rgba,
    pub card: Rgba,
    pub raised: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub outline: Rgba,
    pub primary: Rgba,
    pub on_primary: Rgba,
    pub tertiary: Rgba,
    pub error: Rgba,
}

impl From<&Palette> for Colors {
    fn from(p: &Palette) -> Self {
        let color = |value: &str, fallback| Rgba::try_from(value).unwrap_or_else(|_| rgb(fallback));
        Self {
            surface: color(&p.surface, 0x141318),
            card: color(&p.surface_container_low, 0x1d1b20),
            raised: color(&p.surface_container_high, 0x2b2930),
            text: color(&p.on_surface, 0xe6e0e9),
            muted: color(&p.on_surface_variant, 0xcac4d0),
            outline: color(&p.outline_variant, 0x49454f),
            primary: color(&p.primary, 0x9aa7ff),
            on_primary: color(&p.on_primary, 0x171e4b),
            tertiary: color(&p.tertiary, 0xe2bada),
            error: color(&p.error, 0xffb4ab),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Chip {
    pub monitor: String,
    pub id: i64,
    pub name: String,
    pub active: bool,
    pub occupied: bool,
}

pub(super) fn workspace_output<'a>(
    snapshot: &'a HyprlandSnapshot,
    local: &'a str,
    source: crate::config::WorkspaceMonitor,
) -> &'a str {
    match source {
        crate::config::WorkspaceMonitor::Local => local,
        crate::config::WorkspaceMonitor::Focused => {
            snapshot.focused_monitor().map_or(local, |m| &m.name)
        }
    }
}

fn workspaces(snapshot: &HyprlandSnapshot, output: &str) -> Vec<Chip> {
    let active = snapshot.monitor(output).map(|m| &m.active_workspace);
    snapshot
        .workspaces_for(output)
        .into_iter()
        .map(|workspace| Chip {
            monitor: workspace.monitor.clone(),
            id: workspace.id,
            name: workspace.name.clone(),
            active: active.is_some_and(|a| a.id == workspace.id),
            occupied: workspace.windows > 0,
        })
        .collect()
}

fn compact_dots(chips: &[Chip]) -> Vec<Chip> {
    chips
        .iter()
        .filter(|c| c.occupied || c.active)
        .take(7)
        .cloned()
        .collect()
}

#[derive(Default, PartialEq)]
pub(super) struct Header {
    pub dots: Vec<Chip>,
    pub caption: String,
    pub app_icon: Option<String>,
    pub tray: Vec<TrayItem>,
    pub battery: Option<u8>,
    pub levels: Option<VisualizerLevels>,
    pub playing: bool,
    pub other_sources: usize,
    pub uptime: Option<u64>,
    pub last_update: Option<u64>,
}

impl Header {
    pub(super) fn natural_width(&self) -> f32 {
        let dots: f32 = self
            .dots
            .iter()
            .map(|c| if c.active { 24. } else { 12. })
            .sum();
        let caption = self.caption.chars().take(60).count() as f32;
        80. + dots
            + (8. * caption)
            + if self.other_sources > 0 { 22. } else { 0. }
            + if self.battery.is_some() && !self.playing {
                45.
            } else {
                0.
            }
            + if self.app_icon.is_some() { 20. } else { 0. }
            + if self.levels.is_some() { 42. } else { 0. }
            + if self.tray.is_empty() {
                0.
            } else {
                8. + (self.tray.len() as f32 * 25.).min(120.)
            }
    }
}

/// Discovery always promotes a playing source. Browsing another source is
/// local to this output and never replaces discovery's playback/spectrum state.
pub(super) fn selected_service<'a>(media: &'a MediaState, requested: Option<&str>) -> &'a str {
    requested
        .and_then(|id| media.players.iter().find(|p| p.service == id))
        .map_or(&media.service, |p| p.service.as_str())
}

#[cfg(test)]
pub(super) fn relative_service<'a>(
    media: &'a MediaState,
    selected: Option<&str>,
    step: isize,
) -> Option<&'a str> {
    let current = selected_service(media, selected);
    let index = media.players.iter().position(|p| p.service == current)? as isize;
    let next = (index + step.signum()).rem_euclid(media.players.len() as isize) as usize;
    Some(&media.players[next].service)
}

const HISTORY_TEXT_CHARS: usize = 4096;
/// Body lines shown in a history row before an ellipsis.
pub(super) const HISTORY_BODY_LINES: usize = 6;
/// Summary lines shown in a history row before an ellipsis.
pub(super) const HISTORY_SUMMARY_LINES: usize = 2;

/// GPUI's line clamp only counts wrapped lines, so hard line breaks are capped here.
fn clip_lines(text: &str, max: usize) -> String {
    let mut lines = text.split('\n');
    let kept: Vec<&str> = lines.by_ref().take(max).collect();
    let more = lines.next().is_some();
    let mut out = kept.join("\n");
    if more {
        out.push('…');
    }
    out
}

#[derive(Debug, PartialEq)]
pub(super) struct NotificationRow {
    pub target: NotificationIdentity,
    pub app: String,
    pub summary: String,
    pub body: String,
    pub default_action: Option<NotificationAction>,
    pub icon: Option<String>,
    pub actions: Vec<NotificationAction>,
    pub received: u64,
    pub critical: bool,
}

impl From<&Notification> for NotificationRow {
    fn from(notice: &Notification) -> Self {
        let line = |s: &str| s.chars().take_while(|&c| c != '\n').take(256).collect();
        // Full text, wrapped by the row; the cap only bounds pathological input.
        let text = |s: &str| -> String { s.chars().take(HISTORY_TEXT_CHARS).collect() };
        Self {
            target: notice.identity(),
            app: line(&notice.app_name),
            summary: clip_lines(&text(&notice.summary), HISTORY_SUMMARY_LINES),
            body: clip_lines(&text(&notice.body), HISTORY_BODY_LINES),
            default_action: notice.default_action().cloned(),
            icon: notice.app_icon.clone(),
            actions: notice.actions.clone(),
            received: notice.received_at_unix_seconds,
            critical: notice.urgency == Urgency::Critical,
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Dashboard {
    pub workspace_monitor: String,
    pub workspace: Option<i64>,
    pub hardware: Hardware,
    pub workspaces: Vec<Chip>,
    pub window_title: String,
    pub audio: Option<AudioState>,
    pub brightness: Option<(String, u8)>,
    pub tray: Vec<TrayItem>,
    /// `None` when a notification circle already shows the history.
    pub notifications: Option<Vec<NotificationRow>>,
    pub inhibition: Option<(bool, Option<String>)>,
}

#[derive(Default, PartialEq)]
pub(super) struct Hardware {
    pub stats: HardwareSnapshot,
    pub phones: Vec<PhoneState>,
    pub steam_controllers: Vec<BatteryState>,
}

impl From<&ShellState> for Hardware {
    fn from(state: &ShellState) -> Self {
        Self {
            stats: state.system.hardware.clone(),
            phones: state.phones.clone(),
            steam_controllers: state.steam_controllers.clone(),
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Forecast {
    pub provider: &'static str,
    pub location: String,
    pub current: i32,
    pub description: String,
    pub condition: WeatherCondition,
    pub days: Vec<ForecastDay>,
}

#[derive(PartialEq)]
pub(super) struct ForecastDay {
    pub weekday: String,
    pub condition: WeatherCondition,
    pub description: String,
    pub high: String,
    pub low: String,
}

impl From<&WeatherState> for Forecast {
    fn from(w: &WeatherState) -> Self {
        let day = |d: &WeatherDay| {
            let temp = |v: Option<i32>| v.map_or_else(|| "--°".into(), |v| format!("{v}°"));
            ForecastDay {
                weekday: d.weekday.chars().take(3).collect(),
                condition: d.condition,
                description: d.description.clone(),
                high: temp(d.max_c),
                low: temp(d.min_c),
            }
        };
        Self {
            provider: w.provider.name(),
            location: w.location.clone(),
            current: w.current_c,
            description: w.description.clone(),
            condition: w.condition,
            days: w.days.iter().map(day).collect(),
        }
    }
}

#[derive(PartialEq)]
pub(super) enum Content {
    Pill(Header),
    Peek(Header, Hardware),
    Dashboard(Header, Box<Dashboard>),
    /// The flag is set once a fetch failed with nothing cached.
    Weather(Header, Option<Forecast>, bool),
    Notification(crate::gpui_shell::notices::PillNotice),
    /// The view and whether its preview pane widens the face.
    Search(gpui::AnyView, bool),
    Osd(OsdFace),
}

impl Content {
    pub(super) fn stage(&self) -> Stage {
        match self {
            Self::Pill(h) if h.playing => Stage::Media,
            Self::Pill(_) => Stage::Idle,
            Self::Peek(..) => Stage::Peek,
            Self::Dashboard(..) => Stage::Dashboard,
            Self::Weather(..) => Stage::Weather,
            Self::Notification(_) => Stage::Notification,
            Self::Search(..) => Stage::Search,
            Self::Osd(_) => Stage::Osd,
        }
    }

    /// Whether relative times are on screen and need a periodic refresh.
    pub(super) fn shows_history(&self) -> bool {
        matches!(self, Self::Dashboard(_, d) if d.notifications.as_ref().is_some_and(|n| !n.is_empty()))
    }

    pub(super) fn header(&self) -> Option<&Header> {
        match self {
            Self::Pill(h) | Self::Peek(h, _) | Self::Dashboard(h, _) | Self::Weather(h, ..) => {
                Some(h)
            }
            _ => None,
        }
    }

    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Pill(header) if header.playing => "media",
            Self::Pill(_) | Self::Peek(..) => "compact",
            Self::Dashboard(..) => "dashboard",
            Self::Weather(..) => "weather",
            Self::Notification(_) => "notification",
            Self::Search(..) => "search",
            Self::Osd(_) => "osd",
        }
    }

    pub(super) fn read(
        state: &ShellState,
        output: &str,
        tab: Option<Tab>,
        config: &crate::config::AppConfig,
        hover: bool,
        menu_open: bool,
        compact_spectrum: bool,
    ) -> Self {
        let hyprland = &state.hyprland;
        let output = workspace_output(hyprland, output, config.shell.workspace_monitor);
        let workspaces = workspaces(hyprland, output);
        let active = hyprland
            .active_window
            .as_ref()
            .filter(|w| hyprland.monitor(output).is_some_and(|m| m.id == w.monitor));
        let title = active.map_or("", |w| w.title.as_str());
        let playing = state
            .media
            .as_ref()
            .filter(|m| m.status == PlaybackStatus::Playing && tab.is_none());
        let legacy =
            playing.filter(|_| !config.circles.contains(crate::config::CircleModule::Media));
        let info = state.system.info.as_ref().filter(|_| tab.is_some());
        let header = Header {
            app_icon: legacy.and_then(|m| m.app_icon.clone()),
            tray: if tab.is_none()
                && (hover || menu_open)
                && config.tray.enabled
                && !config.circles.contains(crate::config::CircleModule::Tray)
            {
                state.tray.clone()
            } else {
                Vec::new()
            },
            uptime: info.map(|i| i.uptime_seconds / 60),
            last_update: info.and_then(|i| i.last_update_age_seconds).map(|s| s / 60),
            dots: compact_dots(&workspaces),
            caption: legacy.map_or_else(String::new, |m| {
                if m.title.is_empty() {
                    &m.player
                } else {
                    &m.title
                }
                .clone()
            }),
            battery: state.system.battery.as_ref().map(|b| b.percent),
            levels: (config.media.visualizer && (legacy.is_some() || compact_spectrum))
                .then_some(state.visualizer),
            playing: legacy.is_some(),
            other_sources: legacy.map_or(0, |m| m.players.len().saturating_sub(1)),
        };
        match tab {
            None if hover => Self::Peek(header, Hardware::from(state)),
            None => Self::Pill(header),
            Some(Tab::Weather) => Self::Weather(
                header,
                state.weather.as_ref().map(Forecast::from),
                state.weather.is_none() && state.weather_failed,
            ),
            Some(Tab::Dashboard) => Self::Dashboard(
                header,
                Box::new(Dashboard {
                    workspace_monitor: output.to_owned(),
                    workspace: hyprland.monitor(output).map(|m| m.active_workspace.id),
                    hardware: Hardware::from(state),
                    workspaces: workspaces.into_iter().take(10).collect(),
                    window_title: title.to_owned(),
                    audio: state.system.audio,
                    brightness: state
                        .system
                        .brightness
                        .as_ref()
                        .map(|b| (b.device.clone(), b.percent)),
                    tray: if config.circles.contains(crate::config::CircleModule::Tray) {
                        Vec::new()
                    } else {
                        state.tray.clone()
                    },
                    inhibition: None,
                    notifications: (!config
                        .circles
                        .contains(crate::config::CircleModule::Notifications))
                    .then(|| {
                        state
                            .notifications
                            .iter()
                            .map(NotificationRow::from)
                            .collect()
                    }),
                }),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        HyprlandMonitor, MediaPlayer, NotificationTimeout, Workspace, WorkspaceRef,
    };

    #[test]
    fn browsing_wraps_relative_to_the_selected_player_and_preserves_playback() {
        let player = |service: &str, status| MediaPlayer {
            service: service.into(),
            track_id: None,
            lyrics_text: None,
            local_track_uri: None,
            player: service.into(),
            title: service.into(),
            artist: None,
            primary_artist: None,
            album: None,
            app_icon: None,
            art_url: None,
            position_us: 0,
            position_reported: true,
            length_us: None,
            can_play: true,
            can_pause: true,
            can_go_next: false,
            can_go_previous: false,
            status,
        };
        let a = player("a", PlaybackStatus::Paused);
        let b = player("b", PlaybackStatus::Playing);
        let c = player("c", PlaybackStatus::Paused);
        let mut state = MediaState::from_player(b.clone(), vec![a, b, c]);
        assert_eq!(relative_service(&state, None, 1), Some("c"));
        assert_eq!(relative_service(&state, Some("c"), 1), Some("a"));
        assert_eq!(relative_service(&state, Some("a"), -1), Some("c"));
        state.players.pop();
        assert_eq!(selected_service(&state, Some("c")), "b");
        assert_eq!(state.status, PlaybackStatus::Playing);
        state.players.clear();
        assert_eq!(relative_service(&state, Some("gone"), 1), None);
    }

    #[test]
    fn identical_replacement_text_rebinds_history_controls_to_the_new_delivery() {
        let mut notice = Notification {
            id: 42,
            revision: 1,
            app_name: "Calendar".into(),
            app_icon: None,
            summary: "Meeting".into(),
            body: "Starts now".into(),
            urgency: Urgency::Normal,
            actions: Vec::new(),
            timeout: NotificationTimeout::Default,
            resident: false,
            transient: false,
            received_at_unix_seconds: 0,
        };
        assert!(NotificationRow::from(&notice).default_action.is_none());
        notice.actions.push(NotificationAction {
            key: "default".into(),
            label: "Open meeting".into(),
        });
        let first = NotificationRow::from(&notice);
        notice.revision += 1;
        let replacement = NotificationRow::from(&notice);
        assert_eq!(replacement.target, notice.identity());
        assert_eq!(replacement.default_action.as_ref(), notice.default_action());
        assert_ne!(first, replacement);
    }

    #[test]
    fn history_rows_keep_full_multiline_text_and_only_cap_absurd_input() {
        let notice = Notification {
            id: 1,
            revision: 1,
            app_name: "App\nname".into(),
            app_icon: None,
            summary: format!("{}\nsecond", "s".repeat(300)),
            body: format!("one\ntwo\n{}", "b".repeat(HISTORY_TEXT_CHARS)),
            urgency: Urgency::Normal,
            actions: Vec::new(),
            timeout: NotificationTimeout::Default,
            resident: false,
            transient: false,
            received_at_unix_seconds: 0,
        };
        let row = NotificationRow::from(&notice);
        assert!(!row.critical);
        let critical = Notification {
            urgency: Urgency::Critical,
            ..notice.clone()
        };
        assert!(NotificationRow::from(&critical).critical);
        assert_eq!(clip_lines("a\nb\nc", 2), "a\nb…");
        assert_eq!(clip_lines("a\nb", 2), "a\nb");
        let long = Notification {
            summary: "a\nb\nc\nd".into(),
            ..notice.clone()
        };
        assert_eq!(NotificationRow::from(&long).summary, "a\nb…");
        assert_eq!(row.app, "App");
        assert_eq!(row.summary, notice.summary);
        assert!(row.body.starts_with("one\ntwo\n"));
        assert_eq!(row.body.chars().count(), HISTORY_TEXT_CHARS);
    }

    #[test]
    fn history_refresh_is_wanted_only_for_a_dashboard_with_rows() {
        let dashboard = |rows: Option<Vec<NotificationRow>>| {
            Content::Dashboard(
                Header::default(),
                Box::new(Dashboard {
                    workspace_monitor: String::new(),
                    workspace: None,
                    hardware: Hardware::default(),
                    workspaces: Vec::new(),
                    window_title: String::new(),
                    audio: None,
                    brightness: None,
                    tray: Vec::new(),
                    notifications: rows,
                    inhibition: None,
                }),
            )
        };
        let row = NotificationRow {
            target: NotificationIdentity { id: 1, revision: 1 },
            app: String::new(),
            summary: String::new(),
            body: String::new(),
            default_action: None,
            icon: None,
            actions: Vec::new(),
            received: 0,
            critical: false,
        };
        assert!(dashboard(Some(vec![row])).shows_history());
        assert!(!dashboard(Some(Vec::new())).shows_history());
        assert!(!dashboard(None).shows_history());
        assert!(!Content::Pill(Header::default()).shows_history());
    }

    #[test]
    fn focused_workspaces_follow_focus_and_keep_their_click_target() {
        use crate::config::WorkspaceMonitor::{Focused, Local};
        let mut snapshot = HyprlandSnapshot::default();
        for id in 1..=2 {
            let name = format!("DP-{id}");
            snapshot.monitors.push(HyprlandMonitor {
                id,
                name: name.clone(),
                focused: id == 2,
                fullscreen: false,
                reserved: [0; 4],
                active_workspace: WorkspaceRef {
                    id,
                    name: id.to_string(),
                },
                special_workspace: WorkspaceRef::default(),
            });
            snapshot.workspaces.push(Workspace {
                id,
                name: id.to_string(),
                monitor: name,
                windows: 0,
            });
        }
        let dots = |snapshot: &HyprlandSnapshot, source| {
            compact_dots(&workspaces(
                snapshot,
                workspace_output(snapshot, "DP-1", source),
            ))
        };
        assert_eq!(dots(&snapshot, Local)[0].id, 1);
        let shown = dots(&snapshot, Focused);
        assert_eq!(shown.len(), 1);
        assert!(shown[0].active);
        assert_eq!(shown[0].id, 2);
        snapshot.monitors[1].focused = false;
        assert_eq!(dots(&snapshot, Focused)[0].id, 1);
        assert_eq!(shown[0].monitor, "DP-2");
    }

    #[test]
    fn compact_dots_show_only_the_first_seven_qualifying_workspaces_on_this_output() {
        let mut snapshot = HyprlandSnapshot {
            monitors: vec![HyprlandMonitor {
                reserved: [0; 4],
                id: 2,
                name: "DP-2".into(),
                focused: false,
                fullscreen: false,
                active_workspace: WorkspaceRef {
                    id: 11,
                    name: "11".into(),
                },
                special_workspace: WorkspaceRef::default(),
            }],
            ..Default::default()
        };
        for id in 1..11 {
            snapshot.workspaces.push(Workspace {
                id,
                name: id.to_string(),
                monitor: if id == 1 { "DP-1" } else { "DP-2" }.into(),
                windows: if id == 2 { 0 } else { 1 },
            });
        }
        let dots = compact_dots(&workspaces(&snapshot, "DP-2"));
        assert_eq!(
            dots.iter().map(|c| c.id).collect::<Vec<_>>(),
            [3, 4, 5, 6, 7, 8, 9]
        );
        assert!(!dots.iter().any(|d| d.active));
    }
}
