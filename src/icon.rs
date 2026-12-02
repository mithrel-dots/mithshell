//! Identifiers, glyphs and freedesktop fallback names for shell chrome.

/// A piece of mithshell's own chrome that can be drawn as a glyph.
///
/// Deliberately closed: anything whose icon is chosen at runtime by another
/// program cannot be listed here, because its name is not known until it
/// arrives over D-Bus or IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Icon {
    Close,
    Search,
    Back,
    Forward,
    Refresh,
    Reboot,
    Shutdown,
    Suspend,
    Expand,
    Restore,
    ClearAll,
    Bell,
    BellOff,
    Play,
    Pause,
    Previous,
    Next,
    VolumeMuted,
    VolumeLow,
    VolumeMedium,
    VolumeHigh,
    Brightness,
    Cpu,
    Memory,
    Workspace,
    Addon,
    Loading,
    Executable,
    WeatherClear,
    Phone,
    /// Battery at a percentage, rendered as one of five charge steps.
    ///
    /// `charging` only affects the themed fallback, which has real charging
    /// variants. The glyph path signals charging with a CSS class instead;
    /// see [`Icon::glyph`].
    #[allow(dead_code)] // rendering and tests are complete; no caller builds it yet
    Battery {
        percent: u8,
        charging: bool,
    },
}

/// Every non-parameterised icon, for coverage probing and tests.
#[cfg(any(feature = "gpui-shell", test))]
pub(crate) const SIMPLE_ICONS: &[Icon] = &[
    Icon::Close,
    Icon::Search,
    Icon::Back,
    Icon::Forward,
    Icon::Refresh,
    Icon::Reboot,
    Icon::Shutdown,
    Icon::Suspend,
    Icon::Expand,
    Icon::Restore,
    Icon::ClearAll,
    Icon::Bell,
    Icon::BellOff,
    Icon::Play,
    Icon::Pause,
    Icon::Previous,
    Icon::Next,
    Icon::VolumeMuted,
    Icon::VolumeLow,
    Icon::VolumeMedium,
    Icon::VolumeHigh,
    Icon::Brightness,
    Icon::Cpu,
    Icon::Memory,
    Icon::Workspace,
    Icon::Addon,
    Icon::Loading,
    Icon::Executable,
    Icon::WeatherClear,
    Icon::Phone,
];

/// The five battery charge steps, ordered from empty to full, as
/// `(upper bound inclusive, glyph)`.
const BATTERY_STEPS: [(u8, char); 5] = [
    (10, '\u{f244}'),
    (35, '\u{f243}'),
    (60, '\u{f242}'),
    (85, '\u{f241}'),
    (100, '\u{f240}'),
];

impl Icon {
    /// Every glyph the shell's own chrome can draw.
    #[cfg(feature = "gpui-shell")]
    pub(crate) fn glyphs() -> impl Iterator<Item = char> {
        SIMPLE_ICONS
            .iter()
            .map(|icon| icon.glyph())
            .chain(BATTERY_STEPS.map(|(_, glyph)| glyph))
    }

    /// The Font Awesome codepoint drawn for this icon.
    ///
    /// Font Awesome 4 only distinguishes three speaker levels, so
    /// [`Icon::VolumeLow`] and [`Icon::VolumeMedium`] share a glyph. It also
    /// has no charging-battery icon, so a charging battery keeps its charge
    /// step and is tinted via the `charging` CSS class instead of switching
    /// glyphs. Both fall back to more specific themed icons when glyphs are
    /// unavailable.
    pub(crate) fn glyph(self) -> char {
        match self {
            Self::Close => '\u{f00d}',
            Self::Search => '\u{f002}',
            Self::Back => '\u{f053}',
            Self::Forward => '\u{f054}',
            Self::Refresh | Self::Reboot => '\u{f021}',
            Self::Shutdown => '\u{f011}',
            Self::Suspend => '\u{f186}',
            Self::Expand => '\u{f065}',
            Self::Restore => '\u{f066}',
            Self::ClearAll => '\u{f1f8}',
            Self::Bell => '\u{f0f3}',
            Self::BellOff => '\u{f1f6}',
            Self::Play => '\u{f04b}',
            Self::Pause => '\u{f04c}',
            Self::Previous => '\u{f048}',
            Self::Next => '\u{f051}',
            Self::VolumeMuted => '\u{f026}',
            Self::VolumeLow | Self::VolumeMedium => '\u{f027}',
            Self::VolumeHigh => '\u{f028}',
            Self::Brightness | Self::WeatherClear => '\u{f185}',
            Self::Cpu => '\u{f2db}',
            Self::Memory => '\u{f0a0}',
            Self::Workspace => '\u{f108}',
            Self::Addon => '\u{f12e}',
            Self::Loading => '\u{f110}',
            Self::Executable => '\u{f15b}',
            Self::Phone => '\u{f10b}',
            Self::Battery { percent, .. } => battery_glyph(percent),
        }
    }

    /// The themed icon name used when [`Icon::glyph`] is unavailable.
    ///
    /// Battery uses the standard freedesktop `battery-level-*` names, which
    /// Adwaita, Papirus and Breeze all provide, rather than the `xsi-*` names
    /// this shell previously depended on.
    pub(crate) fn symbolic(self) -> String {
        match self {
            Self::Battery { percent, charging } => {
                let level = (f64::from(percent.min(100)) / 10.0).round() as u8 * 10;
                let suffix = if charging { "-charging" } else { "" };
                format!("battery-level-{level}{suffix}-symbolic")
            }
            other => other.symbolic_static().to_owned(),
        }
    }

    /// The themed name for every icon whose fallback is a fixed string.
    ///
    /// [`Icon::Battery`] has no single name, so it is mapped to the generic
    /// `battery-symbolic` here and given a level-accurate name by
    /// [`Icon::symbolic`].
    fn symbolic_static(self) -> &'static str {
        match self {
            Self::Close => "window-close-symbolic",
            Self::Search => "system-search-symbolic",
            Self::Back => "go-previous-symbolic",
            Self::Forward => "go-next-symbolic",
            Self::Refresh => "view-refresh-symbolic",
            Self::Reboot => "system-reboot-symbolic",
            Self::Shutdown => "system-shutdown-symbolic",
            Self::Suspend => "system-suspend-symbolic",
            Self::Expand => "view-fullscreen-symbolic",
            Self::Restore => "view-restore-symbolic",
            Self::ClearAll => "edit-clear-all-symbolic",
            Self::Bell => "preferences-system-notifications-symbolic",
            Self::BellOff => "notifications-disabled-symbolic",
            Self::Play => "media-playback-start-symbolic",
            Self::Pause => "media-playback-pause-symbolic",
            Self::Previous => "media-skip-backward-symbolic",
            Self::Next => "media-skip-forward-symbolic",
            Self::VolumeMuted => "audio-volume-muted-symbolic",
            Self::VolumeLow => "audio-volume-low-symbolic",
            Self::VolumeMedium => "audio-volume-medium-symbolic",
            Self::VolumeHigh => "audio-volume-high-symbolic",
            Self::Brightness => "display-brightness-symbolic",
            Self::Cpu => "applications-engineering-symbolic",
            Self::Memory => "media-floppy-symbolic",
            Self::Workspace => "focus-windows-symbolic",
            Self::Addon => "application-x-addon-symbolic",
            Self::Loading => "content-loading-symbolic",
            Self::Executable => "application-x-executable-symbolic",
            Self::WeatherClear => "weather-clear-symbolic",
            Self::Phone => "phone-symbolic",
            Self::Battery { .. } => "battery-symbolic",
        }
    }

    /// A human-readable label, used as the accessible name.
    ///
    /// A glyph label otherwise exposes a private-use codepoint to assistive
    /// technology, which a themed `gtk::Image` would have described for us.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Close => "Close",
            Self::Search => "Search",
            Self::Back => "Back",
            Self::Forward => "Forward",
            Self::Refresh => "Reload",
            Self::Reboot => "Restart",
            Self::Shutdown => "Shut down",
            Self::Suspend => "Suspend",
            Self::Expand => "Expand",
            Self::Restore => "Restore",
            Self::ClearAll => "Clear all",
            Self::Bell => "Notifications",
            Self::BellOff => "Notifications silenced",
            Self::Play => "Play",
            Self::Pause => "Pause",
            Self::Previous => "Previous track",
            Self::Next => "Next track",
            Self::VolumeMuted => "Muted",
            Self::VolumeLow => "Volume low",
            Self::VolumeMedium => "Volume medium",
            Self::VolumeHigh => "Volume high",
            Self::Brightness => "Brightness",
            Self::Cpu => "CPU",
            Self::Memory => "Memory",
            Self::Workspace => "Workspace",
            Self::Addon => "Plugin",
            Self::Loading => "Loading",
            Self::Executable => "Application",
            Self::WeatherClear => "Weather",
            Self::Phone => "Phone",
            Self::Battery { .. } => "Battery",
        }
    }
}

/// Maps a charge percentage onto one of the five Font Awesome battery glyphs.
fn battery_glyph(percent: u8) -> char {
    let percent = percent.min(100);
    BATTERY_STEPS
        .iter()
        .find(|(upper, _)| percent <= *upper)
        .map_or(BATTERY_STEPS[BATTERY_STEPS.len() - 1].1, |(_, glyph)| {
            *glyph
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_glyph_is_in_the_stable_font_awesome_range() {
        // Nerd Fonts v3 moved the Material Design Icons block but left Font
        // Awesome alone, so staying inside this range is what lets one table
        // serve both font generations.
        for icon in SIMPLE_ICONS {
            let glyph = icon.glyph() as u32;
            assert!(
                (0xf000..=0xf2ff).contains(&glyph),
                "{icon:?} uses U+{glyph:04X}, outside the stable Font Awesome range",
            );
        }
        for (_, glyph) in BATTERY_STEPS {
            let glyph = glyph as u32;
            assert!(
                (0xf000..=0xf2ff).contains(&glyph),
                "battery step uses U+{glyph:04X}, outside the stable Font Awesome range",
            );
        }
    }

    #[test]
    fn battery_glyph_covers_the_full_range_in_five_steps() {
        let steps: Vec<char> = (0..=100).step_by(5).map(battery_glyph).collect();
        assert_eq!(steps.first(), Some(&'\u{f244}'));
        assert_eq!(steps.last(), Some(&'\u{f240}'));
        // Monotonic: charge never appears to drop as the percentage rises.
        let mut seen = Vec::new();
        for step in steps {
            if seen.last() != Some(&step) {
                seen.push(step);
            }
        }
        assert_eq!(
            seen,
            vec!['\u{f244}', '\u{f243}', '\u{f242}', '\u{f241}', '\u{f240}'],
        );
    }

    #[test]
    fn battery_glyph_saturates_above_full() {
        assert_eq!(battery_glyph(101), '\u{f240}');
        assert_eq!(battery_glyph(255), '\u{f240}');
    }

    #[test]
    fn battery_symbolic_uses_standard_freedesktop_names() {
        // `xsi-*` needs xapp-symbolic-icons installed; these ship with Adwaita,
        // Papirus and Breeze alike.
        let icon = Icon::Battery {
            percent: 44,
            charging: false,
        };
        assert_eq!(icon.symbolic(), "battery-level-40-symbolic");
        let icon = Icon::Battery {
            percent: 96,
            charging: true,
        };
        assert_eq!(icon.symbolic(), "battery-level-100-charging-symbolic");
    }

    #[test]
    fn battery_symbolic_clamps_out_of_range_percentages() {
        let icon = Icon::Battery {
            percent: 200,
            charging: false,
        };
        assert_eq!(icon.symbolic(), "battery-level-100-symbolic");
    }

    #[test]
    fn every_battery_level_maps_to_a_documented_name() {
        for percent in 0..=100u8 {
            let name = Icon::Battery {
                percent,
                charging: false,
            }
            .symbolic();
            let level: u8 = name
                .trim_start_matches("battery-level-")
                .trim_end_matches("-symbolic")
                .parse()
                .expect("level should parse");
            assert_eq!(level % 10, 0, "{name} is not a decile");
            assert!(level <= 100, "{name} exceeds 100");
        }
    }

    #[test]
    fn simple_icons_have_distinct_symbolic_names() {
        let mut names: Vec<&str> = SIMPLE_ICONS.iter().map(|i| i.symbolic_static()).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(count, names.len(), "duplicate themed icon names");
    }
}
