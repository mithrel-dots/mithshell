mod syntax;

use syntax::{LanguageKind, build_configuration, detect_language};

use std::{
    collections::HashMap,
    ffi::CString,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use async_channel::{Receiver, Sender};
use image::ImageReader;
use serde::Deserialize;
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};
use wait_timeout::ChildExt;

const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_TEXT_LINES: usize = 5_000;
const TEXT_PROBE_BYTES: usize = 8 * 1024;
const VIDEO_THUMBNAIL_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const THUMBNAIL_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
const LEGACY_TEMP_GRACE: Duration = Duration::from_secs(60);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(5);

pub const HIGHLIGHT_NAMES: &[&str] = &[
    "attribute",
    "boolean",
    "comment",
    "conditional",
    "constant",
    "constant.builtin",
    "constructor",
    "embedded",
    "exception",
    "function",
    "function.builtin",
    "function.call",
    "function.method",
    "keyword",
    "label",
    "module",
    "namespace",
    "number",
    "operator",
    "property",
    "punctuation",
    "string",
    "string.escape",
    "string.special",
    "tag",
    "type",
    "type.builtin",
    "variable",
    "variable.builtin",
    "variable.parameter",
];

#[derive(Debug, Clone)]
pub struct PreviewRequest {
    pub monitor: String,
    pub generation: u64,
    pub path: PathBuf,
    pub image_size: (i32, i32),
}

#[derive(Debug, Clone)]
pub struct PreviewEvent {
    pub monitor: String,
    pub generation: u64,
    pub result: Result<PreviewData, String>,
}

#[derive(Debug, Clone)]
pub struct PreviewData {
    pub content: PreviewContent,
    pub metadata: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub enum PreviewContent {
    Text {
        text: String,
        highlights: Vec<HighlightSpan>,
    },
    Image(PreviewImage),
    VideoThumbnail(PreviewImage),
    Generic,
}

/// Display-sized pixels decoded on the loader thread, never the original file
/// handed to GtkPicture (which would decode and retain it at full resolution).
#[derive(Debug, Clone)]
pub struct PreviewImage {
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub alpha: bool,
    pub pixels: Vec<u8>,
}

fn preview_image(path: &Path, size: (i32, i32)) -> Result<PreviewImage, String> {
    let pixbuf =
        gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, size.0.max(1), size.1.max(1), true)
            .map_err(|error| format!("cannot decode image preview: {error}"))?;
    Ok(PreviewImage {
        width: pixbuf.width(),
        height: pixbuf.height(),
        stride: pixbuf.rowstride() as usize,
        alpha: pixbuf.has_alpha(),
        pixels: pixbuf.read_pixel_bytes().as_ref().to_vec(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start: i32,
    pub end: i32,
    pub style: usize,
}

struct PreviewEngine {
    highlighter: Highlighter,
    configurations: HashMap<LanguageKind, HighlightConfiguration>,
    last_thumbnail_maintenance: Option<Instant>,
}

impl PreviewEngine {
    fn new() -> Self {
        Self {
            highlighter: Highlighter::new(),
            configurations: HashMap::new(),
            last_thumbnail_maintenance: None,
        }
    }

    fn load(&mut self, path: &Path, image_size: (i32, i32)) -> Result<PreviewData, String> {
        let path = path
            .canonicalize()
            .map_err(|error| format!("cannot resolve preview: {error}"))?;
        let file_metadata = path
            .metadata()
            .map_err(|error| format!("cannot inspect preview: {error}"))?;
        if !file_metadata.is_file() {
            return Err("preview path is not a regular file".into());
        }

        if is_image_path(&path) {
            return load_image(&path, &file_metadata, image_size);
        }
        if is_video_path(&path) {
            return load_video(
                &path,
                &file_metadata,
                image_size,
                &mut self.last_thumbnail_maintenance,
            );
        }
        if let Some(language) = detect_language(&path, None) {
            return self.load_text(&path, &file_metadata, Some(language));
        }

        // Look ahead just far enough to finish any code point split by the probe.
        let mut probe = Vec::with_capacity(TEXT_PROBE_BYTES + 3);
        File::open(&path)
            .and_then(|file| {
                file.take((TEXT_PROBE_BYTES + 3) as u64)
                    .read_to_end(&mut probe)
            })
            .map_err(|error| format!("cannot read preview: {error}"))?;
        let probe_len = probe.len().min(TEXT_PROBE_BYTES);
        if !probe[..probe_len].contains(&0)
            && std::str::from_utf8(&probe)
                .map_or_else(|error| error.valid_up_to() >= probe_len, |_| true)
        {
            return self.load_text(&path, &file_metadata, None);
        }

        Ok(PreviewData {
            content: PreviewContent::Generic,
            metadata: common_metadata(&path, &file_metadata, "Binary"),
        })
    }

    fn load_text(
        &mut self,
        path: &Path,
        metadata: &fs::Metadata,
        language_hint: Option<LanguageKind>,
    ) -> Result<PreviewData, String> {
        let mut bytes = Vec::with_capacity(MAX_TEXT_BYTES.min(metadata.len() as usize));
        File::open(path)
            .map_err(|error| format!("cannot open text preview: {error}"))?
            .take((MAX_TEXT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read text preview: {error}"))?;

        let truncated_bytes = bytes.len() > MAX_TEXT_BYTES;
        bytes.truncate(MAX_TEXT_BYTES);
        let mut text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                let invalid = error.utf8_error();
                if !truncated_bytes || invalid.error_len().is_some() {
                    return Err("text preview is not UTF-8".into());
                }
                // Only an incomplete code point at the byte cap may be dropped.
                // UTF-8 validation already established that this prefix is valid.
                let mut bytes = error.into_bytes();
                bytes.truncate(invalid.valid_up_to());
                // SAFETY: valid_up_to() identifies the fully validated prefix.
                unsafe { String::from_utf8_unchecked(bytes) }
            }
        };
        let language = language_hint.or_else(|| detect_language(path, text.lines().next()));

        let mut line_count = text.lines().count();
        let mut truncated_lines = false;
        if line_count > MAX_TEXT_LINES {
            let end = text
                .match_indices('\n')
                .nth(MAX_TEXT_LINES - 1)
                .map_or(text.len(), |(index, _)| index + 1);
            text.truncate(end);
            line_count = MAX_TEXT_LINES;
            truncated_lines = true;
        }
        let truncated = truncated_bytes || truncated_lines || metadata.len() > text.len() as u64;
        let highlights = language
            .map(|language| self.highlight(language, &text))
            .transpose()?
            .unwrap_or_default();

        let mut fields = common_metadata(path, metadata, "Text");
        fields.push((
            "Language".into(),
            language.map_or("Plain Text", LanguageKind::name).into(),
        ));
        fields.push((
            "Lines".into(),
            if truncated {
                format!("{line_count}+")
            } else {
                line_count.to_string()
            },
        ));
        fields.push(("Encoding".into(), "UTF-8".into()));
        if truncated {
            fields.push((
                "Preview".into(),
                format!(
                    "truncated at {} KiB / {MAX_TEXT_LINES} lines",
                    MAX_TEXT_BYTES / 1024
                ),
            ));
        }
        Ok(PreviewData {
            content: PreviewContent::Text { text, highlights },
            metadata: fields,
        })
    }

    fn highlight(
        &mut self,
        language: LanguageKind,
        source: &str,
    ) -> Result<Vec<HighlightSpan>, String> {
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.configurations.entry(language)
        {
            entry.insert(build_configuration(language)?);
        }
        let configuration = self.configurations.get(&language).unwrap();
        let events = self
            .highlighter
            .highlight(configuration, source.as_bytes(), None, |_| None)
            .map_err(|error| format!("Tree-sitter highlight failed: {error}"))?;
        let mut raw = Vec::new();
        let mut stack = Vec::new();
        for event in events {
            match event.map_err(|error| format!("Tree-sitter highlight failed: {error}"))? {
                HighlightEvent::HighlightStart(highlight) => stack.push(highlight.0),
                HighlightEvent::HighlightEnd => {
                    stack.pop();
                }
                HighlightEvent::Source { start, end } => {
                    if let Some(style) = stack.last().copied()
                        && start < end
                    {
                        raw.push((start, end, style));
                    }
                }
            }
        }
        Ok(byte_spans_to_char_spans(source, &raw))
    }
}

pub fn start_loader(
    event_sender: Sender<PreviewEvent>,
) -> (Sender<PreviewRequest>, thread::JoinHandle<()>) {
    let (request_sender, request_receiver) = async_channel::unbounded();
    let handle = thread::spawn(move || run_loader(request_receiver, event_sender));
    (request_sender, handle)
}

fn run_loader(receiver: Receiver<PreviewRequest>, sender: Sender<PreviewEvent>) {
    let mut engine = PreviewEngine::new();
    while let Ok(request) = receiver.recv_blocking() {
        let pending = coalesce_requests(request, std::iter::from_fn(|| receiver.try_recv().ok()));
        for request in pending {
            let result = engine.load(&request.path, request.image_size);
            let _ = sender.send_blocking(PreviewEvent {
                monitor: request.monitor,
                generation: request.generation,
                result,
            });
        }
    }
}

/// Keeps only the newest queued request per monitor.
///
/// Arrowing through results queues one request per row. Loading each in turn
/// can mean serial ffprobe and ffmpegthumbnailer runs whose output is thrown
/// away on arrival because the selection already moved on.
fn coalesce_requests(
    first: PreviewRequest,
    rest: impl Iterator<Item = PreviewRequest>,
) -> Vec<PreviewRequest> {
    let mut pending: HashMap<String, PreviewRequest> = HashMap::new();
    pending.insert(first.monitor.clone(), first);
    for request in rest {
        pending.insert(request.monitor.clone(), request);
    }
    pending.into_values().collect()
}

fn load_image(
    path: &Path,
    metadata: &fs::Metadata,
    size: (i32, i32),
) -> Result<PreviewData, String> {
    if extension(path) == "svg" {
        let mut source = String::new();
        File::open(path)
            .map_err(|error| format!("cannot open SVG preview: {error}"))?
            .take(128 * 1024)
            .read_to_string(&mut source)
            .map_err(|error| format!("cannot read SVG preview: {error}"))?;
        let mut fields = common_metadata(path, metadata, "Image");
        if let Some((width, height)) = svg_dimensions(&source) {
            fields.push(("Resolution".into(), format!("{width} x {height}")));
        }
        fields.push(("Format".into(), "SVG".into()));
        return Ok(PreviewData {
            content: PreviewContent::Image(preview_image(path, size)?),
            metadata: fields,
        });
    }
    let reader = ImageReader::open(path)
        .map_err(|error| format!("cannot open image preview: {error}"))?
        .with_guessed_format()
        .map_err(|error| format!("cannot detect image format: {error}"))?;
    let format = reader.format();
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("cannot read image dimensions: {error}"))?;
    let mut fields = common_metadata(path, metadata, "Image");
    fields.push(("Resolution".into(), format!("{width} x {height}")));
    if let Some(format) = format {
        fields.push(("Format".into(), format!("{format:?}").to_uppercase()));
    }
    Ok(PreviewData {
        content: PreviewContent::Image(preview_image(path, size)?),
        metadata: fields,
    })
}

fn svg_dimensions(source: &str) -> Option<(SvgNumber, SvgNumber)> {
    let width = svg_attribute(source, "width");
    let height = svg_attribute(source, "height");
    if let (Some(width), Some(height)) = (width, height) {
        return Some((SvgNumber(width), SvgNumber(height)));
    }
    let view_box = svg_attribute_text(source, "viewBox")?;
    let values: Vec<_> = view_box
        .split(|character: char| character.is_ascii_whitespace() || character == ',')
        .filter_map(|value| value.parse::<f64>().ok())
        .collect();
    (values.len() == 4).then(|| (SvgNumber(values[2]), SvgNumber(values[3])))
}

fn svg_attribute(source: &str, name: &str) -> Option<f64> {
    let value = svg_attribute_text(source, name)?;
    let number: String = value
        .chars()
        .take_while(|character| character.is_ascii_digit() || matches!(character, '.' | '-' | '+'))
        .collect();
    number.parse().ok()
}

fn svg_attribute_text<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let start = source.find("<svg")?;
    let element = &source[start..source[start..].find('>')? + start];
    let marker = format!("{name}=");
    let value = &element[element.find(&marker)? + marker.len()..];
    let quote = value.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let value = &value[quote.len_utf8()..];
    Some(&value[..value.find(quote)?])
}

struct SvgNumber(f64);

impl std::fmt::Display for SvgNumber {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.fract() == 0.0 {
            write!(formatter, "{:.0}", self.0)
        } else {
            write!(formatter, "{:.2}", self.0)
        }
    }
}

fn load_video(
    path: &Path,
    metadata: &fs::Metadata,
    size: (i32, i32),
    last_maintenance: &mut Option<Instant>,
) -> Result<PreviewData, String> {
    let probe = run_ffprobe(path)?;
    let stream = probe
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"))
        .ok_or("ffprobe did not report a video stream")?;
    let mut fields = common_metadata(path, metadata, "Video");
    if let (Some(width), Some(height)) = (stream.width, stream.height) {
        fields.push(("Resolution".into(), format!("{width} x {height}")));
    }
    if let Some(codec) = &stream.codec_name {
        fields.push(("Codec".into(), codec.to_uppercase()));
    }
    if let Some(pixel_format) = &stream.pix_fmt {
        fields.push(("Pixel format".into(), pixel_format.clone()));
    }
    if let Some(rate) = stream
        .avg_frame_rate
        .as_deref()
        .and_then(parse_frame_rate)
        .or_else(|| stream.r_frame_rate.as_deref().and_then(parse_frame_rate))
    {
        fields.push(("Frame rate".into(), format!("{rate:.3} fps")));
    }
    if let Some(frames) = &stream.nb_frames {
        fields.push(("Frames".into(), frames.clone()));
    }
    if let Some(duration) = probe
        .format
        .as_ref()
        .and_then(|format| format.duration.as_deref())
        .and_then(|duration| duration.parse::<f64>().ok())
    {
        fields.push(("Duration".into(), format_duration(duration)));
    }
    if let Some(bit_rate) = probe
        .format
        .as_ref()
        .and_then(|format| format.bit_rate.as_deref())
        .and_then(|bit_rate| bit_rate.parse::<u64>().ok())
    {
        fields.push((
            "Bit rate".into(),
            format!("{:.1} Mbit/s", bit_rate as f64 / 1_000_000.0),
        ));
    }
    Ok(PreviewData {
        content: PreviewContent::VideoThumbnail(video_thumbnail(
            path,
            metadata,
            size,
            &preview_cache_dir(),
            last_maintenance,
        )?),
        metadata: fields,
    })
}

fn run_ffprobe(path: &Path) -> Result<FfprobeOutput, String> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start ffprobe: {error}"))?;
    let mut stdout = child.stdout.take().ok_or("ffprobe stdout is unavailable")?;
    let mut stderr = child.stderr.take().ok_or("ffprobe stderr is unavailable")?;
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let status = child
        .wait_timeout(PROCESS_TIMEOUT)
        .map_err(|error| format!("cannot wait for ffprobe: {error}"))?;
    let status = if let Some(status) = status {
        status
    } else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("ffprobe timed out".into());
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| "ffprobe stdout reader panicked")?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "ffprobe stderr reader panicked")?;
    if !status.success() {
        return Err(String::from_utf8_lossy(&stderr).trim().to_owned());
    }
    serde_json::from_slice(&stdout).map_err(|error| format!("invalid ffprobe JSON: {error}"))
}

fn video_thumbnail(
    path: &Path,
    metadata: &fs::Metadata,
    size: (i32, i32),
    cache: &Path,
    last_maintenance: &mut Option<Instant>,
) -> Result<PreviewImage, String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(cache)
        .map_err(|error| format!("cannot create preview cache: {error}"))?;
    let directory = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(cache)
        .map_err(|error| format!("cannot open preview cache: {error}"))?;
    let cache_metadata = directory
        .metadata()
        .map_err(|error| format!("cannot inspect preview cache: {error}"))?;
    let uid = effective_uid();
    if cache_metadata.uid() != uid || cache_metadata.mode() & 0o022 != 0 {
        return Err("preview cache is writable by other users".into());
    }
    video_thumbnail_in_directory(path, metadata, size, &directory, uid, last_maintenance)
}

fn video_thumbnail_in_directory(
    path: &Path,
    metadata: &fs::Metadata,
    size: (i32, i32),
    directory: &File,
    uid: u32,
    last_maintenance: &mut Option<Instant>,
) -> Result<PreviewImage, String> {
    // Coordinate writers and keep a cached file from being pruned while decoding.
    directory
        .lock()
        .map_err(|error| format!("cannot lock preview cache: {error}"))?;

    let cache_path = descriptor_path(directory);
    let cache = Path::new(&cache_path);
    if last_maintenance.is_none_or(|last| last.elapsed() >= THUMBNAIL_MAINTENANCE_INTERVAL) {
        let _ = prune_video_thumbnails(cache, VIDEO_THUMBNAIL_CACHE_BYTES, uid);
        *last_maintenance = Some(Instant::now());
    }
    let output = video_thumbnail_path(cache, path, metadata);
    let vacant = match File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(&output)
    {
        Ok(file)
            if file
                .metadata()
                .is_ok_and(|metadata| owned_thumbnail(&metadata, uid)) =>
        {
            return preview_image(Path::new(&descriptor_path(&file)), size);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        _ => false,
    };

    let (temporary, cacheable) = transient_thumbnail(directory)
        .map_err(|error| format!("cannot create temporary video thumbnail: {error}"))?;
    generate_video_thumbnail(path, &temporary)?;
    let temporary_path = descriptor_path(&temporary);
    let image = preview_image(Path::new(&temporary_path), size)?;
    if vacant
        && cacheable
        && let Ok(metadata) = temporary.metadata()
        && let Some(remaining) = VIDEO_THUMBNAIL_CACHE_BYTES.checked_sub(metadata.len())
        && prune_video_thumbnails(cache, remaining, uid).is_ok()
    {
        *last_maintenance = Some(Instant::now());
        publish_thumbnail(directory, &temporary_path, &output);
    }
    Ok(image)
}

fn descriptor_path(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn transient_thumbnail(directory: &File) -> io::Result<(File, bool)> {
    // The encoder only gets an anonymous inode, so interruption cannot leave a temp name.
    if let Ok(file) = File::options()
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_TMPFILE)
        .open(descriptor_path(directory))
    {
        return Ok((file, true));
    }
    // SAFETY: the name is NUL-terminated and no other pointers are passed.
    let fd = unsafe { libc::memfd_create(c"mithshell-thumbnail".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new descriptor, now owned by File.
    Ok((unsafe { File::from_raw_fd(fd) }, false))
}

fn publish_thumbnail(directory: &File, descriptor_path: &str, output: &Path) {
    let source = CString::new(descriptor_path).expect("generated descriptor path");
    let name = CString::new(output.file_name().unwrap().as_encoded_bytes())
        .expect("generated thumbnail name");
    // SAFETY: both C strings and the directory descriptor remain live through linkat.
    // Only the procfs descriptor is followed; an existing destination is never replaced.
    unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            source.as_ptr(),
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        );
    }
}

fn video_thumbnail_path(cache: &Path, path: &Path, metadata: &fs::Metadata) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|modified| modified.as_nanos())
        .hash(&mut hasher);
    cache.join(format!("{:016x}.png", hasher.finish()))
}

fn owned_thumbnail(metadata: &fs::Metadata, uid: u32) -> bool {
    metadata.is_file() && metadata.uid() == uid && metadata.nlink() == 1
}

fn thumbnail_key(key: &str) -> bool {
    key.len() == 16
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn recover_legacy_thumbnail(
    cache: &Path,
    entry: &fs::DirEntry,
    name: &str,
    uid: u32,
) -> io::Result<()> {
    let Some((key, pid)) = name
        .strip_suffix(".tmp.png")
        .and_then(|name| name.split_once('.'))
    else {
        return Ok(());
    };
    if !thumbnail_key(key) || pid.starts_with('0') || !pid.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Ok(());
    }
    let Ok(pid) = pid.parse::<libc::pid_t>() else {
        return Ok(());
    };
    let metadata = entry.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid {
        return Ok(());
    }
    // Repair only the exact two-link pair created by the old publication code.
    let published = metadata.nlink() == 2
        && cache
            .join(format!("{key}.png"))
            .symlink_metadata()
            .is_ok_and(|final_file| {
                final_file.dev() == metadata.dev() && final_file.ino() == metadata.ino()
            });
    // Legacy encoders may still be finishing after the parent disappeared.
    let abandoned = metadata.nlink() == 1
        && metadata
            .modified()
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age >= LEGACY_TEMP_GRACE)
        && process_is_gone(pid);
    if published || abandoned {
        fs::remove_file(entry.path())?;
    }
    Ok(())
}

fn process_is_gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 checks existence without sending a signal.
    (unsafe { libc::kill(pid, 0) }) == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn prune_video_thumbnails(cache: &Path, budget: u64, uid: u32) -> io::Result<()> {
    let mut completed = Vec::new();
    for entry in fs::read_dir(cache)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.strip_suffix(".png").is_some_and(thumbnail_key) {
            completed.push(entry);
        } else {
            recover_legacy_thumbnail(cache, &entry, name, uid)?;
        }
    }
    // Recovery may have changed the link count of a completed thumbnail.
    let mut entries = Vec::new();
    let mut total = 0_u128;
    for entry in completed {
        let metadata = entry.metadata()?;
        if owned_thumbnail(&metadata, uid) {
            total += u128::from(metadata.len());
            entries.push((metadata.modified()?, entry.path(), metadata.len()));
        }
    }
    let budget = u128::from(budget);
    if total > budget {
        entries.sort_unstable();
        for (_, path, bytes) in entries {
            fs::remove_file(path)?;
            total -= u128::from(bytes);
            if total <= budget {
                break;
            }
        }
    }
    Ok(())
}

fn generate_video_thumbnail(path: &Path, temporary: &File) -> Result<(), String> {
    let output = temporary.try_clone().map_err(|error| {
        format!("cannot share temporary thumbnail with ffmpegthumbnailer: {error}")
    })?;
    let mut child = Command::new("ffmpegthumbnailer")
        .arg("-i")
        .arg(path)
        .arg("-o")
        .arg("/proc/self/fd/1")
        .args(["-s", "512", "-t", "10", "-q", "8", "-c", "png"])
        .stdout(output)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start ffmpegthumbnailer: {error}"))?;
    let status = child.wait_timeout(PROCESS_TIMEOUT);
    if !matches!(status, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    let status = status
        .map_err(|error| format!("cannot wait for ffmpegthumbnailer: {error}"))?
        .ok_or("video thumbnail timed out")?;
    if !status.success() {
        return Err("ffmpegthumbnailer could not generate a preview".into());
    }
    Ok(())
}

fn common_metadata(path: &Path, metadata: &fs::Metadata, kind: &str) -> Vec<(String, String)> {
    vec![
        (
            "File".into(),
            path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into(),
            ),
        ),
        ("Type".into(), kind.into()),
        ("Size".into(), human_size(metadata.len())),
    ]
}

fn preview_cache_dir() -> PathBuf {
    crate::config::cache_dir()
        .map(|path| path.join("previews"))
        .unwrap_or_else(|_| {
            std::env::temp_dir().join(format!("mithshell-previews-{}", effective_uid()))
        })
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no pointers and has no preconditions.
    unsafe { libc::geteuid() }
}

fn is_image_path(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tiff" | "tif" | "svg" | "avif"
    )
}

fn is_video_path(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "wmv" | "flv" | "mpeg" | "mpg"
    )
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

fn parse_frame_rate(value: &str) -> Option<f64> {
    if let Some((numerator, denominator)) = value.split_once('/') {
        let numerator = numerator.parse::<f64>().ok()?;
        let denominator = denominator.parse::<f64>().ok()?;
        (denominator != 0.0).then_some(numerator / denominator)
    } else {
        value.parse().ok()
    }
}

fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn byte_spans_to_char_spans(source: &str, spans: &[(usize, usize, usize)]) -> Vec<HighlightSpan> {
    let mut boundaries: Vec<_> = spans
        .iter()
        .flat_map(|(start, end, _)| [*start, *end])
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut offsets = HashMap::with_capacity(boundaries.len());
    let mut chars = source.char_indices().peekable();
    let mut count = 0_i32;
    for boundary in boundaries {
        while chars.peek().is_some_and(|(byte, _)| *byte < boundary) {
            chars.next();
            count += 1;
        }
        offsets.insert(boundary, count);
    }
    spans
        .iter()
        .filter_map(|(start, end, style)| {
            Some(HighlightSpan {
                start: *offsets.get(start)?,
                end: *offsets.get(end)?,
                style: *style,
            })
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    nb_frames: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(monitor: &str, generation: u64, path: &str) -> PreviewRequest {
        PreviewRequest {
            image_size: (640, 480),
            monitor: monitor.to_owned(),
            generation,
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn only_the_newest_request_per_monitor_is_loaded() {
        let pending = coalesce_requests(
            request("DP-1", 1, "/a"),
            [
                request("DP-1", 2, "/b"),
                request("DP-2", 7, "/c"),
                request("DP-1", 3, "/d"),
            ]
            .into_iter(),
        );

        assert_eq!(pending.len(), 2, "one request survives per monitor");
        let dp1 = pending
            .iter()
            .find(|request| request.monitor == "DP-1")
            .unwrap();
        assert_eq!(dp1.generation, 3, "superseded requests are dropped");
        assert_eq!(dp1.path, PathBuf::from("/d"));
        let dp2 = pending
            .iter()
            .find(|request| request.monitor == "DP-2")
            .unwrap();
        assert_eq!(dp2.generation, 7, "other monitors are not discarded");
    }

    #[test]
    fn a_lone_request_is_preserved() {
        let pending = coalesce_requests(request("DP-1", 1, "/a"), std::iter::empty());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].generation, 1);
    }

    fn temporary_path(extension: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mithshell-preview-test-{}-{}.{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("worker"),
            extension
        ))
    }

    #[test]
    fn thumbnail_pruning_is_oldest_first_and_leaves_foreign_entries_alone() {
        use std::{fs::FileTimes, os::unix::fs::symlink};

        let cache = temporary_path("cache");
        fs::create_dir(&cache).unwrap();
        let oldest = cache.join("0000000000000001.png");
        let middle = cache.join("0000000000000002.png");
        let newest = cache.join("0000000000000003.png");
        for (path, bytes, timestamp) in [(&newest, 5, 3), (&oldest, 3, 1), (&middle, 4, 2)] {
            fs::write(path, vec![b'x'; bytes]).unwrap();
            File::open(path)
                .unwrap()
                .set_times(
                    FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(timestamp)),
                )
                .unwrap();
        }
        let foreign = cache.join("keep.png");
        let temporary = cache.join("0000000000000004.123.tmp.png");
        let link = cache.join("0000000000000005.png");
        let hard_link = cache.join("0000000000000006.png");
        let directory = cache.join("0000000000000007.png");
        let uppercase = cache.join("ABCDEF0123456789.png");
        fs::write(&foreign, b"foreign data").unwrap();
        fs::write(&temporary, b"in progress").unwrap();
        symlink(&foreign, &link).unwrap();
        fs::hard_link(&foreign, &hard_link).unwrap();
        fs::create_dir(&directory).unwrap();
        fs::write(&uppercase, b"foreign data").unwrap();

        let uid = effective_uid();
        prune_video_thumbnails(&cache, 12, uid).unwrap();
        assert!(oldest.is_file());
        prune_video_thumbnails(&cache, 9, uid).unwrap();
        assert!(!oldest.exists());
        assert!(middle.is_file());
        prune_video_thumbnails(&cache, 8, uid).unwrap();
        assert!(!middle.exists());
        assert!(newest.is_file());
        assert!(link.is_symlink());
        assert!(directory.is_dir());
        for path in [&foreign, &temporary, &hard_link, &uppercase] {
            assert!(path.is_file(), "{path:?} was removed");
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn thumbnail_cache_hit_prunes_on_first_use_and_repairs_interrupted_publication() {
        let cache = temporary_path("cache");
        fs::create_dir(&cache).unwrap();
        let source = cache.join("source.mp4");
        fs::write(&source, b"cache hit must not need a valid video").unwrap();
        let metadata = source.metadata().unwrap();
        let output = video_thumbnail_path(&cache, &source, &metadata);
        image::RgbImage::new(16, 8).save(&output).unwrap();
        let interrupted = output.with_extension("2147483647.tmp.png");
        fs::hard_link(&output, &interrupted).unwrap();
        let over_budget = cache.join("0123456789abcdef.png");
        let create_over_budget = || {
            let file = File::create_new(&over_budget).unwrap();
            file.set_len(VIDEO_THUMBNAIL_CACHE_BYTES + 1).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
                .unwrap();
        };
        create_over_budget();
        let mut last_maintenance = None;
        let thumbnail =
            video_thumbnail(&source, &metadata, (8, 8), &cache, &mut last_maintenance).unwrap();

        assert_eq!((thumbnail.width, thumbnail.height), (8, 4));
        assert!(!interrupted.exists());
        assert_eq!(output.metadata().unwrap().nlink(), 1);
        assert!(!over_budget.exists());

        create_over_budget();
        video_thumbnail(&source, &metadata, (8, 8), &cache, &mut last_maintenance).unwrap();
        assert!(over_budget.is_file());
        last_maintenance = Instant::now().checked_sub(THUMBNAIL_MAINTENANCE_INTERVAL);
        video_thumbnail(&source, &metadata, (8, 8), &cache, &mut last_maintenance).unwrap();
        assert!(!over_budget.exists());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn thumbnail_lookup_and_prune_stay_in_the_open_cache_after_parent_is_swapped() {
        use std::os::unix::fs::symlink;

        let root = temporary_path("cache");
        let parent = root.join("parent");
        let moved = root.join("moved");
        let cache = parent.join("previews");
        fs::create_dir_all(&cache).unwrap();
        let source = root.join("source.mp4");
        fs::write(&source, b"cache hit does not need a video").unwrap();
        let metadata = source.metadata().unwrap();
        let output = video_thumbnail_path(&cache, &source, &metadata);
        image::RgbImage::new(16, 8).save(&output).unwrap();
        let oversized = "0123456789abcdef.png";
        let create_oversized = || {
            let file = File::create_new(cache.join(oversized)).unwrap();
            file.set_len(VIDEO_THUMBNAIL_CACHE_BYTES + 1).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
                .unwrap();
        };
        create_oversized();
        let directory = File::open(&cache).unwrap();
        fs::rename(&parent, &moved).unwrap();
        fs::create_dir_all(&cache).unwrap();
        create_oversized();
        image::RgbImage::new(8, 16).save(&output).unwrap();
        let foreign_link = cache.join("0123456789abcdee.png");
        symlink(&source, &foreign_link).unwrap();

        let thumbnail = video_thumbnail_in_directory(
            &source,
            &metadata,
            (8, 8),
            &directory,
            effective_uid(),
            &mut None,
        )
        .unwrap();

        assert_eq!((thumbnail.width, thumbnail.height), (8, 4));
        assert!(!moved.join("previews").join(oversized).exists());
        assert_eq!(
            cache.join(oversized).metadata().unwrap().len(),
            VIDEO_THUMBNAIL_CACHE_BYTES + 1
        );
        assert_eq!(image::image_dimensions(output).unwrap(), (8, 16));
        assert_eq!(foreign_link.read_link().unwrap(), source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn thumbnail_recovery_preserves_live_temps_and_unrelated_links() {
        use std::os::unix::fs::symlink;

        let cache = temporary_path("cache");
        fs::create_dir(&cache).unwrap();
        let stale_temp = cache.join("0000000000000001.2147483647.tmp.png");
        let active_temp = cache.join(format!("0000000000000002.{}.tmp.png", std::process::id()));
        let foreign = cache.join("0000000000000003.02147483647.tmp.png");
        let final_file = cache.join("0000000000000004.png");
        let extra_link = cache.join("0000000000000004.2147483647.tmp.png");
        let foreign_link = cache.join("foreign.png");
        let symbolic_link = cache.join("0000000000000005.2147483647.tmp.png");
        let unrelated_link = cache.join("0000000000000006.2147483647.tmp.png");
        let recent_temp = cache.join("0000000000000007.2147483647.tmp.png");
        for path in [&stale_temp, &active_temp, &foreign, &final_file] {
            let file = File::create_new(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
                .unwrap();
        }
        fs::hard_link(&final_file, &extra_link).unwrap();
        fs::hard_link(&final_file, &foreign_link).unwrap();
        symlink(&foreign, &symbolic_link).unwrap();
        fs::hard_link(&foreign, &unrelated_link).unwrap();
        File::create_new(&recent_temp).unwrap();

        prune_video_thumbnails(&cache, 0, effective_uid()).unwrap();

        assert!(!stale_temp.exists());
        for path in [
            &active_temp,
            &foreign,
            &final_file,
            &extra_link,
            &foreign_link,
            &unrelated_link,
            &recent_temp,
        ] {
            assert!(path.is_file(), "{path:?} was removed");
        }
        assert!(symbolic_link.is_symlink());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn interrupted_anonymous_thumbnail_leaves_no_name_and_publish_never_replaces() {
        use std::{io::Write, os::unix::fs::symlink};

        let cache = temporary_path("cache");
        fs::create_dir(&cache).unwrap();
        let directory = File::open(&cache).unwrap();
        let (mut incomplete, _) = transient_thumbnail(&directory).unwrap();
        incomplete.write_all(b"partial thumbnail").unwrap();
        drop(incomplete);
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);

        let (complete, cacheable) = transient_thumbnail(&directory).unwrap();
        let descriptor_path = format!("/proc/self/fd/{}", complete.as_raw_fd());
        image::RgbImage::new(16, 8)
            .save_with_format(&descriptor_path, image::ImageFormat::Png)
            .unwrap();
        let thumbnail = preview_image(Path::new(&descriptor_path), (8, 8)).unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (8, 4));
        if cacheable {
            let occupied = cache.join("0000000000000001.png");
            symlink("foreign.png", &occupied).unwrap();
            publish_thumbnail(&directory, &descriptor_path, &occupied);
            assert_eq!(occupied.read_link().unwrap(), Path::new("foreign.png"));
            let vacant = cache.join("0000000000000002.png");
            publish_thumbnail(&directory, &descriptor_path, &vacant);
            assert_eq!(vacant.metadata().unwrap().nlink(), 1);
            assert_eq!(
                fs::read(&vacant).unwrap(),
                fs::read(&descriptor_path).unwrap()
            );
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn detects_common_languages_and_shebangs() {
        assert_eq!(
            detect_language(Path::new("main.rs"), None),
            Some(LanguageKind::Rust)
        );
        assert_eq!(
            detect_language(Path::new("view.tsx"), None),
            Some(LanguageKind::Tsx)
        );
        assert_eq!(
            detect_language(Path::new("script"), Some("#!/usr/bin/env python3")),
            Some(LanguageKind::Python)
        );
    }

    #[test]
    fn converts_utf8_byte_ranges_to_character_ranges() {
        let spans = byte_spans_to_char_spans("a😀bc", &[(1, 5, 2), (5, 7, 3)]);
        assert_eq!(
            spans,
            [
                HighlightSpan {
                    start: 1,
                    end: 2,
                    style: 2
                },
                HighlightSpan {
                    start: 2,
                    end: 4,
                    style: 3
                }
            ]
        );
    }

    #[test]
    fn parses_frame_rate_and_formats_duration() {
        assert_eq!(parse_frame_rate("30000/1001").unwrap().round(), 30.0);
        assert_eq!(parse_frame_rate("0/0"), None);
        assert_eq!(format_duration(3723.0), "1:02:03");
    }

    #[test]
    fn parses_ffprobe_metadata() {
        let probe: FfprobeOutput = serde_json::from_str(
            r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"avg_frame_rate":"60/1"}],"format":{"duration":"12.5","bit_rate":"4000000"}}"#,
        )
        .unwrap();
        assert_eq!(probe.streams[0].width, Some(1920));
        assert_eq!(probe.format.unwrap().duration.as_deref(), Some("12.5"));
    }

    #[test]
    fn tree_sitter_highlights_rust() {
        let mut engine = PreviewEngine::new();
        let spans = engine
            .highlight(LanguageKind::Rust, "fn main() { let value = 1; }")
            .unwrap();
        assert!(!spans.is_empty());
    }

    #[test]
    fn builds_every_bundled_highlight_configuration() {
        for language in [
            LanguageKind::Rust,
            LanguageKind::C,
            LanguageKind::Cpp,
            LanguageKind::Go,
            LanguageKind::Python,
            LanguageKind::JavaScript,
            LanguageKind::TypeScript,
            LanguageKind::Tsx,
            LanguageKind::Bash,
            LanguageKind::Json,
            LanguageKind::Toml,
            LanguageKind::Yaml,
            LanguageKind::Html,
            LanguageKind::Css,
            LanguageKind::Markdown,
        ] {
            build_configuration(language)
                .unwrap_or_else(|error| panic!("{}: {error}", language.name()));
        }
    }

    #[test]
    fn loads_highlighted_text_metadata() {
        let path = temporary_path("rs");
        fs::write(&path, "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
        let mut engine = PreviewEngine::new();
        let preview = engine.load(&path, (640, 480)).unwrap();
        fs::remove_file(path).unwrap();
        let PreviewContent::Text { text, highlights } = preview.content else {
            panic!("expected text preview");
        };
        assert_eq!(text.lines().count(), 3);
        assert!(!highlights.is_empty());
        assert!(
            preview
                .metadata
                .contains(&("Language".into(), "Rust".into()))
        );
        assert!(preview.metadata.contains(&("Lines".into(), "3".into())));
    }

    #[test]
    fn text_probe_accepts_only_valid_utf8_across_its_boundary() {
        let path = temporary_path("unknown");
        let mut engine = PreviewEngine::new();
        for (suffix, is_text) in [
            ("😀".as_bytes(), true),
            (&[0xf0, 0x9f, 0x98][..], false),
            (&[0xf0, b'a'][..], false),
            (&[0xff, b'a'][..], false),
            (b"\0a", false),
        ] {
            let mut bytes = vec![b'a'; TEXT_PROBE_BYTES - 1];
            bytes.extend_from_slice(suffix);
            fs::write(&path, bytes).unwrap();
            let preview = engine.load(&path, (640, 480)).unwrap();
            assert_eq!(
                matches!(preview.content, PreviewContent::Text { .. }),
                is_text
            );
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn text_byte_cap_only_discards_an_incomplete_final_code_point() {
        let path = temporary_path("txt");
        for character in ["é", "€", "😀"] {
            for split in 1..character.len() {
                let prefix = "a".repeat(MAX_TEXT_BYTES - split);
                fs::write(&path, format!("{prefix}{character}suffix")).unwrap();
                let preview = PreviewEngine::new()
                    .load_text(&path, &path.metadata().unwrap(), None)
                    .unwrap();
                let PreviewContent::Text { text, .. } = preview.content else {
                    panic!("expected text preview");
                };
                assert_eq!(text, prefix);
                assert!(preview.metadata.iter().any(|(key, _)| key == "Preview"));
            }
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn malformed_text_is_rejected_and_the_next_preview_loads() {
        let path = temporary_path("rs");
        let mut engine = PreviewEngine::new();
        // An interior error with a large valid suffix used to trigger quadratic
        // rescanning and silently discard everything after the invalid byte.
        let mut bytes = vec![b'a'; MAX_TEXT_BYTES + 1];
        bytes[MAX_TEXT_BYTES / 2] = 0xff;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            engine.load(&path, (640, 480)).unwrap_err(),
            "text preview is not UTF-8"
        );
        // Incomplete encoding at EOF (including exactly at the cap) is not
        // truncation introduced by the preview and must also be rejected.
        for length in [7, MAX_TEXT_BYTES] {
            let mut bytes = vec![b'a'; length];
            bytes[length - 1] = 0xe2;
            fs::write(&path, bytes).unwrap();
            assert!(engine.load(&path, (640, 480)).is_err());
        }
        fs::write(&path, "fn main() {}\n").unwrap();
        let preview = engine.load(&path, (640, 480)).unwrap();
        fs::remove_file(path).unwrap();
        let PreviewContent::Text { text, .. } = preview.content else {
            panic!("expected text preview");
        };
        assert_eq!(text, "fn main() {}\n");
    }

    #[test]
    fn reads_image_resolution_without_full_ui() {
        let path = temporary_path("png");
        image::RgbImage::new(3, 2).save(&path).unwrap();
        let mut engine = PreviewEngine::new();
        let preview = engine.load(&path, (640, 480)).unwrap();
        fs::remove_file(path).unwrap();
        assert!(matches!(preview.content, PreviewContent::Image(_)));
        assert!(
            preview
                .metadata
                .contains(&("Resolution".into(), "3 x 2".into()))
        );
    }

    #[test]
    fn image_preview_retains_only_display_sized_pixels_and_original_metadata() {
        let path = temporary_path("png");
        image::RgbImage::new(2400, 1200).save(&path).unwrap();
        let preview = PreviewEngine::new().load(&path, (320, 240)).unwrap();
        fs::remove_file(path).unwrap();
        let PreviewContent::Image(image) = preview.content else {
            panic!("expected image")
        };
        assert_eq!((image.width, image.height), (320, 160));
        assert!(image.pixels.len() <= 320 * 160 * 4);
        assert!(
            preview
                .metadata
                .contains(&("Resolution".into(), "2400 x 1200".into()))
        );
    }

    #[test]
    fn reads_svg_dimensions_from_view_box() {
        let dimensions = svg_dimensions(r#"<svg viewBox="0 0 1280 720"></svg>"#).unwrap();
        assert_eq!(dimensions.0.to_string(), "1280");
        assert_eq!(dimensions.1.to_string(), "720");
    }
}
