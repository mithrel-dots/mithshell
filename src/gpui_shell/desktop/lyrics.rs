//! Lyrics source selection and bounded, in-memory state for the desktop runtime.
use std::{
    collections::VecDeque,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{
    gpui_shell::desktop_widgets::{LyricsFrame, TimedLine},
    http,
    media::MAX_LYRICS_BYTES,
    state::MediaPlayer,
};

const MAX_LINES: usize = 512;
const MAX_LINE_BYTES: usize = 512;
const CACHE_SIZE: usize = 16;
const LRCLIB_URL: &str = "https://lrclib.net/api/get";
static REMOTE_COOLDOWN: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Track {
    service: String,
    id: Option<String>,
    title: String,
    artist: Option<String>,
    primary_artist: Option<String>,
    album: Option<String>,
    length_us: Option<i64>,
    text: Option<Arc<str>>,
    uri: Option<String>,
}

impl From<&MediaPlayer> for Track {
    fn from(player: &MediaPlayer) -> Self {
        Self {
            service: player.service.clone(),
            id: player.track_id.clone(),
            title: player.title.clone(),
            artist: player.artist.clone(),
            primary_artist: player.primary_artist.clone(),
            album: player.album.clone(),
            length_us: player.length_us,
            text: player.lyrics_text.clone(),
            uri: player.local_track_uri.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Document {
    Synced(Vec<TimedLine>),
    Plain(Vec<String>),
    Instrumental,
    Missing,
}

impl Document {
    pub(super) fn frame(&self, position_us: Option<i64>) -> LyricsFrame<'_> {
        match self {
            Self::Synced(lines) => LyricsFrame::Synced {
                lines,
                active: position_us.and_then(|position| {
                    lines
                        .partition_point(|line| line.position_us <= position)
                        .checked_sub(1)
                }),
            },
            Self::Plain(lines) => LyricsFrame::Plain { lines },
            Self::Instrumental => LyricsFrame::Instrumental,
            Self::Missing => LyricsFrame::Missing,
        }
    }

    pub(super) fn next_cue(&self, position_us: i64) -> Option<i64> {
        let Self::Synced(lines) = self else {
            return None;
        };
        lines
            .get(lines.partition_point(|line| line.position_us <= position_us))
            .map(|line| line.position_us)
    }
}

/// A queued worker checks this before file access and before each HTTP call.
/// A blocking request already on the wire can finish but its result is discarded.
pub(super) struct Request {
    pub(super) track: Track,
    live: Arc<AtomicBool>,
}

impl Request {
    pub(super) fn new(track: Track) -> Self {
        Self {
            track,
            live: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(super) fn token(&self) -> Arc<AtomicBool> {
        self.live.clone()
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct Cache(VecDeque<(Track, Arc<Document>, Instant)>);

impl Cache {
    pub(super) fn get(&mut self, track: &Track) -> Option<Arc<Document>> {
        let now = Instant::now();
        self.0.retain(|(_, _, expires)| *expires > now);
        let index = self.0.iter().position(|(key, _, _)| key == track)?;
        let entry = self.0.remove(index)?;
        let document = entry.1.clone();
        self.0.push_back(entry);
        Some(document)
    }

    pub(super) fn insert(&mut self, track: Track, document: Arc<Document>) {
        if self.0.len() == CACHE_SIZE {
            self.0.pop_front();
        }
        let seconds = match *document {
            Document::Synced(_) | Document::Instrumental => 15 * 60,
            Document::Plain(_) | Document::Missing => 60,
        };
        self.0.push_back((
            track,
            document,
            Instant::now() + Duration::from_secs(seconds),
        ));
    }
}

pub(super) fn load(track: &Track, remote: bool, live: &AtomicBool) -> Document {
    let allowed = || live.load(Ordering::Acquire);
    if !allowed() {
        return Document::Missing;
    }
    let embedded = track
        .text
        .as_deref()
        .map(parse)
        .unwrap_or(Document::Missing);
    if matches!(embedded, Document::Synced(_)) {
        return embedded;
    }
    let sidecar = track
        .uri
        .as_deref()
        .and_then(read_sidecar)
        .map(|text| parse(&text))
        .unwrap_or(Document::Missing);
    if matches!(sidecar, Document::Synced(_)) {
        return sidecar;
    }
    let local = if embedded == Document::Missing {
        sidecar
    } else {
        embedded
    };

    if remote && let Some(remote) = lookup(track, allowed) {
        match remote {
            Document::Synced(_) => return remote,
            Document::Plain(_) | Document::Instrumental if local == Document::Missing => {
                return remote;
            }
            _ => {}
        }
    }
    local
}

fn read_sidecar(uri: &str) -> Option<String> {
    let (path, host) = glib::filename_from_uri(uri).ok()?;
    if host.is_some_and(|host| !host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let sidecar = path.with_extension("lrc");
    if path == sidecar {
        return None;
    }
    // A FIFO can sit at the sidecar path. Open without blocking and only read
    // regular files. The read itself is capped even if the file grows.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(sidecar)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_LYRICS_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= MAX_LYRICS_BYTES).then_some(text)
}

fn parse(text: &str) -> Document {
    let Some(text) = bounded_text(text) else {
        return Document::Missing;
    };
    let mut lines = Vec::new();
    let mut plain = Vec::new();
    let mut offset_us = 0;

    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some((tag, "")) = split_tag(line)
            && let Some((name, value)) = tag.split_once(':')
            && name.bytes().all(|byte| byte.is_ascii_alphabetic())
        {
            if name.eq_ignore_ascii_case("offset")
                && let Ok(offset_ms) = value.trim().parse::<i64>()
            {
                offset_us = offset_ms.saturating_mul(1_000);
            }
            continue;
        }
        let mut rest = line;
        let mut first = lines.len();
        while lines.len() < MAX_LINES
            && let Some((tag, tail)) = split_tag(rest)
            && let Some(position_us) = timestamp(tag)
        {
            lines.push(TimedLine {
                position_us,
                text: String::new(),
            });
            rest = tail.trim_start();
        }
        if first < lines.len() {
            let text = limit_line(rest.trim());
            while first < lines.len() {
                lines[first].text = text.to_owned();
                first += 1;
            }
        } else if lines.len() < MAX_LINES && plain.len() < MAX_LINES {
            plain.push(limit_line(line).to_owned());
        }
    }
    if lines.iter().any(|line| !line.text.is_empty()) {
        for line in &mut lines {
            // A positive LRC offset advances the cue.
            line.position_us = line.position_us.saturating_sub(offset_us).max(0);
        }
        lines.sort_by_key(|line| line.position_us);
        Document::Synced(lines)
    } else if !plain.is_empty() {
        Document::Plain(plain)
    } else {
        Document::Missing
    }
}

fn bounded_text(text: &str) -> Option<&str> {
    (text.len() <= MAX_LYRICS_BYTES).then(|| text.trim_start_matches('\u{feff}'))
}

fn limit_line(line: &str) -> &str {
    &line[..line.floor_char_boundary(MAX_LINE_BYTES.min(line.len()))]
}

fn split_tag(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix('[')?.split_once(']')
}

fn timestamp(tag: &str) -> Option<i64> {
    let (minutes, seconds) = tag.split_once(':')?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let decimal = |text: &str, max_len: usize| -> Option<i64> {
        if text.is_empty() || text.len() > max_len || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    let minutes = decimal(minutes, 3)?;
    let seconds = decimal(seconds, 2)?;
    if seconds >= 60 {
        return None;
    }
    let fraction_us = match fraction.len() {
        0 => 0,
        n => decimal(fraction, 3)? * 10_i64.pow(6 - n as u32),
    };
    Some((minutes * 60 + seconds) * 1_000_000 + fraction_us)
}

fn lookup(track: &Track, allowed: impl Fn() -> bool) -> Option<Document> {
    let artist = query_field(track.artist.as_deref()?)?;
    let title = query_field(&track.title)?;
    let album = track.album.as_deref().and_then(query_field);
    let duration = ((track.length_us? as f64) / 1_000_000.).round() as u32;
    if !(1..=3600).contains(&duration) {
        return None;
    }

    // Serialize HTTP across config reloads. This runs on the background
    // executor, and a retired waiter checks its token before making any request.
    let mut cooldown = REMOTE_COOLDOWN.lock().ok()?;
    if cooldown.is_some_and(|until| until > Instant::now()) {
        return None;
    }
    let primary = track
        .primary_artist
        .as_deref()
        .and_then(query_field)
        .filter(|name| *name != artist);
    // Reissues and compilations can have the same recording under a different album.
    let by_album = std::iter::once(artist)
        .chain(primary)
        .map(|name| (name, album));
    let any_album = album.map(|_| (primary.unwrap_or(artist), None));
    for (artist, album) in by_album.chain(any_album) {
        if !allowed() {
            return None;
        }
        let mut request = http::agent()
            .get(LRCLIB_URL)
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .header(
                "User-Agent",
                concat!("mithshell/", env!("CARGO_PKG_VERSION")),
            )
            .query("track_name", title)
            .query("artist_name", artist)
            .query("duration", duration.to_string());
        if let Some(album) = album {
            request = request.query("album_name", album);
        }
        let mut response = request.call().ok()?;
        match response.status().as_u16() {
            200 => {
                let body = response
                    .body_mut()
                    .with_config()
                    .limit(512 * 1024)
                    .read_to_string()
                    .ok()?;
                let record = serde_json::from_str::<RemoteRecord>(&body).ok()?;
                if let Some(document) = record.matched(title, artist, duration) {
                    return Some(document);
                }
            }
            404 => {}
            429 => {
                let retry_seconds = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u32>().ok())
                    .map_or(60, u64::from);
                *cooldown = Some(Instant::now() + Duration::from_secs(retry_seconds + 1));
                break;
            }
            _ => break,
        }
    }
    None
}

fn query_field(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty() && text.len() <= 512).then_some(text)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteRecord {
    track_name: String,
    artist_name: String,
    duration: f64,
    instrumental: bool,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}

impl RemoteRecord {
    fn matched(self, title: &str, artist: &str, duration: u32) -> Option<Document> {
        let same_text = |a: &str, b: &str| a.trim().to_lowercase() == b.to_lowercase();
        if !same_text(&self.track_name, title)
            || !same_text(&self.artist_name, artist)
            || (self.duration - f64::from(duration)).abs() > 2.0
        {
            return None;
        }
        if self.instrumental {
            return Some(Document::Instrumental);
        }
        if let Some(synced) = self.synced_lyrics.as_deref()
            && let document @ Document::Synced(_) = parse(synced)
        {
            return Some(document);
        }
        self.plain_lyrics
            .as_deref()
            .and_then(bounded_text)
            .map(|text| {
                let lines: Vec<_> = text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .take(MAX_LINES)
                    .map(|line| limit_line(line).to_owned())
                    .collect();
                if lines.is_empty() {
                    Document::Missing
                } else {
                    Document::Plain(lines)
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrc_orders_repeated_cues_and_applies_offset_and_silence() {
        let lyrics = parse(
            "\u{feff}[ar:Fixture]\r\n[00:04][00:01.25] Rain taps\r\n\
                           [00:02.375] \r\n[00:03.5] Birds wake\n[offset:+250]",
        );
        let active = |position| match lyrics.frame(position) {
            LyricsFrame::Synced { lines, active } => active.map(|i| lines[i].text.as_str()),
            _ => panic!("expected synced lyrics"),
        };
        assert_eq!(active(None), None);
        assert_eq!(active(Some(999_999)), None);
        assert_eq!(active(Some(1_000_000)), Some("Rain taps"));
        assert_eq!(lyrics.next_cue(1_000_000), Some(2_125_000));
        assert_eq!(active(Some(2_125_000)), Some(""));
        assert_eq!(active(Some(3_250_000)), Some("Birds wake"));
        assert_eq!(active(Some(3_750_000)), Some("Rain taps"));
        assert_eq!(lyrics.next_cue(3_750_000), None);
        let delayed = parse("[offset:-250]\n[00:00.500] Rain taps");
        assert_eq!(delayed.next_cue(0), Some(750_000));
    }

    #[test]
    fn plain_text_and_empty_timed_files_do_not_claim_sync() {
        assert_eq!(
            parse("[ti:Night Transit]\nA bell rings"),
            Document::Plain(vec!["A bell rings".into()])
        );
        assert_eq!(parse("[00:05.120]"), Document::Missing);
        assert_eq!(parse(&"x".repeat(MAX_LYRICS_BYTES + 1)), Document::Missing);
    }

    #[test]
    fn resolves_escaped_local_track_uris_and_ignores_remote_file_hosts() {
        let directory = std::env::temp_dir().join(format!(
            "mithshell-lyrics-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let song = directory.join("Rivers at night.flac");
        let sidecar = song.with_extension("lrc");
        let timestamped = "[00:05.120] A bell rings";
        std::fs::write(&sidecar, timestamped).unwrap();
        let local = glib::filename_to_uri(&song, None).unwrap();
        let remote = glib::filename_to_uri(&song, Some("other-host")).unwrap();
        let local_content = read_sidecar(&local);
        let remote_content = read_sidecar(&remote);
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(local.contains("Rivers%20at%20night.flac"));
        assert_eq!(local_content.as_deref(), Some(timestamped));
        assert_eq!(remote_content, None);
    }

    #[test]
    fn remote_record_checks_track_identity_and_can_mark_instrumentals() {
        let record = |duration, instrumental| RemoteRecord {
            track_name: "HARBOR".into(),
            artist_name: "Luna Vale".into(),
            duration,
            instrumental,
            synced_lyrics: None,
            plain_lyrics: Some("A bell rings".into()),
        };
        assert_eq!(
            record(103.2, false).matched("harbor", "Luna Vale", 100),
            None
        );
        assert_eq!(
            record(100.0, false).matched("harbor", "Juno Arc", 100),
            None
        );
        assert_eq!(
            record(100.2, true).matched("harbor", "Luna Vale", 100),
            Some(Document::Instrumental)
        );
        assert_eq!(
            record(100.2, false).matched("harbor", "Luna Vale", 100),
            Some(Document::Plain(vec!["A bell rings".into()]))
        );
    }
}
