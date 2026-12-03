//! Recent GinkGo note titles from the installed `ginkgo-cli`. Runs off the UI
//! thread; errors never carry note text so they are safe to log.

use std::{
    io::Read,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use wait_timeout::ChildExt;

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
pub(super) const SHOWN: usize = 5;

#[derive(Deserialize)]
struct Note {
    title: String,
    created_at: String,
}

pub(super) fn fetch() -> Result<Vec<String>> {
    // Without `--export` the CLI leaves note bodies out of the listing.
    let mut child = Command::new("ginkgo-cli")
        .args(["note", "list", "--output", "ndjson"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot start ginkgo-cli")?;
    let stdout = child
        .stdout
        .take()
        .context("ginkgo-cli stdout unavailable")?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.take(MAX_OUTPUT).read_to_end(&mut bytes);
        bytes
    });
    let Some(status) = child.wait_timeout(TIMEOUT)? else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("ginkgo-cli timed out");
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("ginkgo-cli reader panicked"))?;
    if !status.success() {
        bail!("ginkgo-cli exited with {status}");
    }
    parse(&String::from_utf8_lossy(&bytes))
}

fn parse(ndjson: &str) -> Result<Vec<String>> {
    let utc = glib::TimeZone::utc();
    let mut notes = ndjson
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let note: Note = serde_json::from_str(line)
                .map_err(|_| anyhow::anyhow!("ginkgo-cli printed an unreadable note"))?;
            let created = glib::DateTime::from_iso8601(&note.created_at, Some(&utc)).ok();
            Ok((created, note.title))
        })
        .collect::<Result<Vec<_>>>()?;
    // Newest first; notes with an unreadable timestamp sort last.
    notes.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(notes
        .into_iter()
        .filter_map(|(_, title)| {
            let line = title.lines().map(str::trim).find(|line| !line.is_empty())?;
            Some(line.to_owned())
        })
        .take(SHOWN)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn newest_five_titles_by_creation_time() {
        let line = |title: &str, at: &str| {
            format!(r#"{{"id":"x","title":"{title}","body":"","tags":[],"created_at":"{at}"}}"#)
        };
        let input = [
            line("b", "2026-10-29T12:29:54.2Z"),
            line("old", "2026-01-01T00:00:00Z"),
            line("a", "2026-10-29T12:29:54.265281954Z"),
            line("  ", "2026-11-01T00:00:00Z"),
            line("c", "2026-10-20T00:00:00Z"),
            line("\\n second\\nthird", "2026-10-19T00:00:00Z"),
            line("d", "2026-10-18T00:00:00Z"),
            line("e", "2026-10-17T00:00:00Z"),
        ]
        .join("\n");
        assert_eq!(parse(&input).unwrap(), ["a", "b", "c", "second", "d"]);
        assert!(parse("").unwrap().is_empty());
        assert!(parse("not json").is_err());
    }
}
