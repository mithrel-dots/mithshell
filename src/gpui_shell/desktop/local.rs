//! User-owned checklist and agenda files. Reading and updating them happens off the UI thread.

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use gio::prelude::*;
use serde::Deserialize;

use crate::config::DesktopWidgetsConfig;

use crate::gpui_shell::desktop_widgets::{AgendaEvent, DesktopTask};

#[derive(Default, PartialEq)]
pub(in crate::gpui_shell) struct LocalData {
    pub tasks: Vec<DesktopTask>,
    pub agenda: Vec<AgendaEvent>,
    pub disk_percent: Option<f64>,
}

impl LocalData {
    pub fn read(config: &DesktopWidgetsConfig) -> Self {
        Self {
            tasks: config
                .tasks_file
                .as_deref()
                .filter(|_| config.tasks && !config.ginkgo_notes)
                .and_then(|path| fs::read_to_string(path).ok())
                .map_or_else(Vec::new, |text| tasks(&text)),
            agenda: config
                .agenda_file
                .as_deref()
                .filter(|_| config.agenda)
                .and_then(|path| fs::read_to_string(path).ok())
                .map_or_else(Vec::new, |text| agenda(&text)),
            disk_percent: config
                .system
                .then(|| disk_percent(config.disk_path.as_deref().unwrap_or(Path::new("/"))))
                .flatten(),
        }
    }
}

fn task(index: usize, line: &str) -> Option<DesktopTask> {
    let line = line.trim_start();
    let (marker, title) = line.split_once("] ")?;
    let done = match marker {
        "- [ " => false,
        "- [x" | "- [X" => true,
        _ => return None,
    };
    let title = title.trim();
    (!title.is_empty()).then(|| DesktopTask {
        index,
        title: title.into(),
        done,
    })
}

fn tasks(text: &str) -> Vec<DesktopTask> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| task(index, line))
        .collect()
}

fn toggle(text: &str, expected: &DesktopTask) -> Result<String> {
    let mut start = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index == expected.index {
            ensure!(
                task(index, line).as_ref() == Some(expected),
                "checklist row changed since it was displayed"
            );
            let marker = start + line.len() - line.trim_start().len() + 3;
            let mut result = text.to_owned();
            result.replace_range(marker..marker + 1, if expected.done { " " } else { "x" });
            return Ok(result);
        }
        start += line.len();
    }
    anyhow::bail!("checklist row no longer exists")
}

pub(super) fn toggle_task(
    path: &Path,
    task: &DesktopTask,
    allowed: impl Fn() -> bool,
) -> Result<Vec<DesktopTask>> {
    let file = gio::File::for_path(path);
    let (contents, etag) = file.load_contents(gio::Cancellable::NONE)?;
    let etag = etag.context("checklist file did not supply an update token")?;
    let text = toggle(std::str::from_utf8(&contents)?, task)?;
    ensure!(allowed(), "session lock is active");
    file.replace_contents(
        text.as_bytes(),
        Some(&etag),
        false,
        gio::FileCreateFlags::NONE,
        gio::Cancellable::NONE,
    )?;
    Ok(tasks(&text))
}

#[derive(Deserialize)]
struct AgendaFile {
    events: Vec<AgendaEntry>,
}

#[derive(Deserialize)]
struct AgendaEntry {
    starts_at: String,
    title: String,
}

fn agenda(text: &str) -> Vec<AgendaEvent> {
    let Ok(file) = toml::from_str::<AgendaFile>(text) else {
        return Vec::new();
    };
    let Ok(now) = glib::DateTime::now_local() else {
        return Vec::new();
    };
    let timezone = glib::TimeZone::local();
    let mut events: Vec<_> = file
        .events
        .into_iter()
        .filter_map(|event| {
            let time = glib::DateTime::from_iso8601(&event.starts_at, Some(&timezone)).ok()?;
            let title = event.title.trim();
            (!title.is_empty() && time >= now).then(|| AgendaEvent {
                starts_at: time.to_local().unwrap_or(time),
                title: title.into(),
            })
        })
        .collect();
    events.sort_by(|first, second| first.starts_at.cmp(&second.starts_at));
    events
}

fn disk_percent(path: &Path) -> Option<f64> {
    let stats = rustix::fs::statvfs(path).ok()?;
    let used = stats.f_blocks.saturating_sub(stats.f_bfree);
    // Compare used blocks to the space available to an unprivileged user, as df does.
    let capacity = used.checked_add(stats.f_bavail)?;
    (capacity > 0).then(|| 100. * used as f64 / capacity as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checklist_updates_only_the_selected_marker_and_rejects_stale_rows() {
        let source = "# Notes\r\n\r\n  - [X] Existing\r\n- [ ] New";
        let parsed = tasks(source);
        assert_eq!(parsed.len(), 2);
        let changed = toggle(source, &parsed[1]).unwrap();
        assert_eq!(changed, "# Notes\r\n\r\n  - [X] Existing\r\n- [x] New");
        assert!(toggle(&changed, &parsed[1]).is_err());
        assert_eq!(
            toggle(source, &parsed[0]).unwrap(),
            "# Notes\r\n\r\n  - [ ] Existing\r\n- [ ] New"
        );
    }

    #[test]
    fn agenda_uses_upcoming_events_in_time_order() {
        let events = agenda(
            r#"
[[events]]
starts_at = "9998-12-03T19:00:00Z"
title = "Later"

[[events]]
starts_at = "9998-12-03T14:00:00+01:00"
title = "Earlier"

[[events]]
starts_at = "2001-12-03T12:00:00Z"
title = "Past"
"#,
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event.title.as_str())
                .collect::<Vec<_>>(),
            ["Earlier", "Later"]
        );
    }
}
