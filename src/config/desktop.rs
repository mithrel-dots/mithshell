use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopDisk {
    pub name: String,
    pub mount_point: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DesktopWidgetsConfig {
    pub clock: bool,
    pub weather: bool,
    pub tasks: bool,
    pub agenda: bool,
    pub system: bool,
    pub now_playing: bool,
    pub lyrics: bool,
    pub lyrics_remote: bool,
    pub github: bool,
    /// Shows recent GinkGo note titles in the Tasks slot instead of the checklist.
    pub ginkgo_notes: bool,
    pub tasks_file: Option<PathBuf>,
    pub agenda_file: Option<PathBuf>,
    pub disk_path: Option<PathBuf>,
    pub disks: Vec<DesktopDisk>,
    pub github_user: Option<String>,
}

impl DesktopWidgetsConfig {
    #[cfg(feature = "gpui-shell")]
    pub(crate) fn enabled(&self) -> bool {
        self.clock
            || self.weather
            || self.tasks
            || self.agenda
            || self.system
            || self.now_playing
            || self.lyrics
            || self.github
            || self.ginkgo_notes
    }
}

#[cfg(test)]
mod tests {
    use crate::config::AppConfig;

    #[test]
    fn desktop_widgets_are_independent_and_opt_in() {
        let defaults = AppConfig::default().desktop_widgets;
        assert_eq!(defaults, Default::default());
        let config: AppConfig =
            toml::from_str("[desktop_widgets]\nnow_playing = true\ntasks_file = 'tasks.md'")
                .unwrap();
        assert_eq!(
            config.desktop_widgets,
            super::DesktopWidgetsConfig {
                now_playing: true,
                tasks_file: Some("tasks.md".into()),
                ..Default::default()
            }
        );
        let lyrics: AppConfig =
            toml::from_str("[desktop_widgets]\nlyrics = true\nlyrics_remote = true").unwrap();
        assert!(lyrics.desktop_widgets.lyrics);
        assert!(lyrics.desktop_widgets.lyrics_remote);
        assert!(!lyrics.desktop_widgets.now_playing);
        let notes: AppConfig = toml::from_str("[desktop_widgets]\nginkgo_notes = true").unwrap();
        assert!(notes.desktop_widgets.ginkgo_notes && notes.desktop_widgets.enabled());
    }
}
