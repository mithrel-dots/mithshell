//! Selected-file previews use the same coalescing decoder as GTK did. Nothing on the UI thread
//! opens plugin-supplied paths or retains a full-resolution source.
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::VecDeque,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_channel::Sender;
use rune::{
    ColorSpan, Cursor, El, GrowthSpec, Pixels, PointerButton, PointerEvent, ScrollSpec, SurfaceFit,
    Tx, tok::TextStyle,
};

use super::{Icon, SearchView, pane::Previewable, styles};
use crate::{
    motion::Transition,
    preview::{
        self, HIGHLIGHT_NAMES, HighlightSpan, PreviewContent, PreviewData, PreviewImage,
        PreviewRequest,
    },
    rune_shell::{
        styles::{Rgba, rgb, rgba},
        ui::{self, Me, State, Task},
    },
    tarragon::TarragonResult,
};

/// The key of the text body.
pub(super) const TEXT: &str = "preview-text";
const PANEL: &str = "box.island-surface.search-content box.search-preview";

struct Loader {
    requests: Sender<PreviewRequest>,
    active: Option<Me<SearchView>>,
    waiting: VecDeque<(Me<SearchView>, PreviewRequest)>,
}

thread_local! {
    static LOADER: RefCell<Option<Loader>> = const { RefCell::new(None) };
}

fn with_loader<R>(f: impl FnOnce(&mut Loader) -> R) -> Option<R> {
    LOADER.with(|loader| loader.borrow_mut().as_mut().map(f))
}

impl Loader {
    fn start() -> Self {
        let (events, incoming) = async_channel::bounded(1);
        let (requests, _) = preview::start_loader(events);
        ui::detach(async move {
            while let Ok(event) = incoming.recv().await {
                let generation = event.generation;
                let result = ui::background(move || event.result.and_then(prepare)).await;
                let result = result.unwrap_or_else(|| Err("Preview worker unavailable".into()));
                ui::post(move |_, _| {
                    let view = with_loader(|loader| {
                        let completed = loader.active.take();
                        loader.start_next();
                        completed
                    });
                    if let Some(view) = view.flatten() {
                        view.send(move |view, _| {
                            if view.preview.generation == generation {
                                view.preview.result = Some(result);
                            }
                        });
                    }
                });
            }
        });
        Self {
            requests,
            active: None,
            waiting: VecDeque::new(),
        }
    }

    fn submit(request: PreviewRequest, view: Me<SearchView>) -> bool {
        LOADER.with(|loader| {
            let mut loader = loader.borrow_mut();
            let loader = loader.get_or_insert_with(Self::start);
            loader.forget(&request.monitor);
            loader.waiting.push_back((view, request));
            loader.start_next()
        })
    }

    fn forget(&mut self, session: &str) {
        self.waiting
            .retain(|(_, request)| request.monitor != session);
    }

    // One decode in flight and at most one waiting selection per open session,
    // even while a slow thumbnailer is running on another monitor.
    fn start_next(&mut self) -> bool {
        if self.active.is_none()
            && let Some((view, request)) = self.waiting.pop_front()
        {
            if self.requests.try_send(request).is_err() {
                return false;
            }
            self.active = Some(view);
        }
        true
    }
}

pub(super) struct Preview {
    /// Tells the loader's sessions apart.
    session: String,
    key: Option<FileKey>,
    generation: u64,
    debounce: Option<Task>,
    result: Option<Result<Prepared, String>>,
}

#[derive(PartialEq)]
struct FileKey {
    submission: u64,
    plugin: String,
    id: String,
    path: String,
    size: (i32, i32),
}

impl Default for Preview {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            session: NEXT.fetch_add(1, Ordering::Relaxed).to_string(),
            key: None,
            generation: 0,
            debounce: None,
            result: None,
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        with_loader(|loader| loader.forget(&self.session));
    }
}

impl Preview {
    /// Load the selected file again.
    pub fn forget(&mut self) {
        self.show(None);
    }

    fn show(&mut self, key: Option<FileKey>) {
        self.generation = self.generation.wrapping_add(1);
        self.debounce = None;
        self.result = None;
        self.key = key;
        with_loader(|loader| loader.forget(&self.session));
    }
}

struct Prepared {
    metadata: String,
    body: Body,
}

enum Body {
    Picture(Pixels),
    Text { lines: Arc<[Line]>, widest: usize },
    Icon,
}

struct Line {
    text: String,
    colors: Vec<ColorSpan>,
}

/// One line such as "Go · 228 lines · 6.7 KiB"; the title already names the file.
fn compact_metadata(fields: &[(String, String)]) -> String {
    let field = |name: &str| {
        fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let lines = field("Lines").map(|n| format!("{n} lines"));
    [
        field("Type").filter(|&kind| kind != "Text"),
        field("Language"),
        lines.as_deref(),
        field("Resolution"),
        field("Duration"),
        field("Size"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

fn prepare(data: PreviewData) -> Result<Prepared, String> {
    let metadata = compact_metadata(&data.metadata);
    let body = match data.content {
        PreviewContent::Image(image) | PreviewContent::VideoThumbnail(image) => {
            let (width, height, pixels) = texture(image)?;
            Body::Picture(Pixels::from_rgba(width, height, pixels))
        }
        PreviewContent::Text { text, highlights } => {
            let lines = highlighted_lines(&text, &highlights);
            let widest = lines
                .iter()
                .enumerate()
                .max_by_key(|(_, line)| line.text.chars().count())
                .map_or(0, |(i, _)| i);
            Body::Text {
                lines: lines.into(),
                widest,
            }
        }
        PreviewContent::Generic => Body::Icon,
    };
    Ok(Prepared { metadata, body })
}

/// Tightly packed RGBA.
fn texture(image: PreviewImage) -> Result<(u32, u32, Vec<u8>), String> {
    let error = "Invalid preview pixel layout";
    let width = usize::try_from(image.width).map_err(|_| error)?;
    let height = usize::try_from(image.height).map_err(|_| error)?;
    let channels = if image.alpha { 4 } else { 3 };
    let row_bytes = width.checked_mul(channels).ok_or(error)?;
    if width == 0
        || height == 0
        || row_bytes > image.stride
        || (height - 1)
            .checked_mul(image.stride)
            .and_then(|n| n.checked_add(row_bytes))
            .is_none_or(|n| n > image.pixels.len())
    {
        return Err(error.into());
    }
    let mut rgba = Vec::with_capacity(
        width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(error)?,
    );
    for row in image.pixels.chunks(image.stride).take(height) {
        for pixel in row[..row_bytes].chunks_exact(channels) {
            rgba.extend_from_slice(&pixel[..3]);
            rgba.push(pixel.get(3).copied().unwrap_or(255));
        }
    }
    Ok((width as u32, height as u32, rgba))
}

fn highlight(style: usize) -> Rgba {
    let name = HIGHLIGHT_NAMES.get(style).copied().unwrap_or("");
    rgb(match name.split('.').next().unwrap_or("") {
        "comment" => 0x7f849c,
        "keyword" | "conditional" | "exception" => 0xcba6f7,
        "string" => 0xa6e3a1,
        "number" | "boolean" | "constant" => 0xfab387,
        "function" | "method" | "constructor" => 0x89b4fa,
        "type" | "module" | "namespace" => 0xf9e2af,
        "property" | "attribute" => 0x94e2d5,
        "tag" | "label" => 0xf38ba8,
        "operator" | "punctuation" => 0xbac2de,
        _ => 0xcdd6f4,
    })
}

fn highlighted_lines(text: &str, spans: &[HighlightSpan]) -> Vec<Line> {
    // GTK's TextBuffer uses character offsets. Rune colors per-line byte ranges.
    let boundaries: Vec<_> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let mut spans = spans
        .iter()
        .filter_map(|span| {
            let start = *boundaries.get(span.start as usize)?;
            let end = *boundaries.get(span.end as usize)?;
            (start < end).then(|| (start..end, highlight(span.style)))
        })
        .peekable();
    let mut offset = 0;
    text.split('\n')
        .map(|line| {
            let end = offset + line.len();
            let mut colors = Vec::new();
            while let Some((range, color)) = spans.peek() {
                if range.start >= end {
                    break;
                }
                if range.end > offset {
                    colors.push(ColorSpan::new(
                        range.start.saturating_sub(offset) as u32,
                        (range.end.min(end) - offset) as u32,
                        (*color).into(),
                    ));
                }
                if range.end > end {
                    break;
                }
                spans.next();
            }
            offset = end + 1;
            Line {
                text: line.to_owned(),
                colors,
            }
        })
        .collect()
}

/// A label whose lines are `line` apart.
fn text(class: &str, content: &str, size: f32, line: f32) -> El {
    let path = format!("{PANEL} label.{class}");
    let font = TextStyle {
        line_height: line,
        ..styles::font(&path, size)
    };
    styles::text(&path, content.to_owned(), size).font(font)
}

impl SearchView {
    fn selected_result(&self) -> Option<&TarragonResult> {
        let page = &self.session.page;
        // A finished session has no current query, but the island still fades its card out.
        let ended = page.snapshot.as_deref().filter(|_| self.closed);
        ended.or_else(|| page.current())?.list.get(page.selected)
    }

    /// Load the selected result's file. Returns whether another one is shown now.
    pub(super) fn sync_preview(&mut self, tx: &mut Tx) -> bool {
        let viewport = self.viewport.get();
        let physical = |n: f32| (n * tx.scale()).ceil().clamp(1., 2048.) as i32;
        let image_size = (physical(viewport.width * 0.5), physical(viewport.height));
        let page = &self.session.page;
        let key = page.current().and_then(|s| {
            let row = s.list.get(page.selected)?;
            (!row.preview_path.is_empty()).then(|| FileKey {
                submission: s.submission,
                plugin: row.plugin.clone(),
                id: row.id.clone(),
                path: row.preview_path.clone(),
                size: image_size,
            })
        });
        if self.preview.key == key {
            return false;
        }
        self.preview.show(key);
        let Some(key) = &self.preview.key else {
            return true;
        };
        let path = &key.path;
        if !Path::new(path).is_absolute() || path.contains('\0') {
            self.preview.result = Some(Err("File preview requires a local absolute path".into()));
            return true;
        }
        let request = PreviewRequest {
            monitor: self.preview.session.clone(),
            generation: self.preview.generation,
            path: path.into(),
            image_size,
        };
        let debounce = self.me().after(Duration::from_millis(80), move |view, _| {
            view.preview.debounce = None;
            if view.preview.generation == request.generation
                && !Loader::submit(request, view.me().clone())
            {
                view.preview.result = Some(Err("Preview worker unavailable".into()));
            }
        });
        self.preview.debounce = Some(debounce);
        true
    }

    fn previewable(&self) -> Previewable {
        match (&self.preview.key, &self.preview.result) {
            (None, _) => Previewable::No,
            (Some(_), None) => Previewable::Loading,
            // Icon fallbacks and failed previews keep the launcher narrow.
            (
                Some(_),
                Some(Ok(Prepared {
                    body: Body::Icon, ..
                }))
                | Some(Err(_)),
            ) => Previewable::No,
            (Some(_), Some(_)) => Previewable::Yes,
        }
    }

    /// Open the pane once content has loaded and close it after a settled debounce.
    pub(super) fn sync_pane(&mut self) {
        let now = Instant::now();
        if let Some(open) = self.reveal.update(now, self.previewable()) {
            let transition = if open {
                Transition::ContainerExpand
            } else {
                Transition::ContainerCollapse
            };
            self.fade
                .retarget(f32::from(open), transition, !ui::reduce_motion());
            if let super::Place::Island(island) = &self.place {
                // It is what polls this view.
                island.send(move |island, _| island.set_launcher_wide(open));
            }
        }
        match self.reveal.collapse_at() {
            None => self.collapse = None,
            Some(at) if self.collapse.is_none() => {
                let collapse = self
                    .me()
                    .after(at.saturating_duration_since(now), |view, _| {
                        view.collapse = None;
                    });
                self.collapse = Some(collapse);
            }
            Some(_) => {}
        }
    }

    pub(super) fn preview_panel(&self) -> El {
        let u = self.rem / 16.;
        let row = self.selected_result();
        let title = row.map_or("Select a result", |r| {
            if r.label.is_empty() { &r.id } else { &r.label }
        });
        let panel = rune::col()
            .key("file-preview")
            .role("group")
            .label("Selected result preview")
            .w_full()
            .h_full()
            .padding(14. * u)
            .gap(9. * u)
            .radius(18. * u)
            .border(1., styles::Rgba::TRANSPARENT.into());
        let mut panel = styles::apply(PANEL, panel).clip_rounded(18. * u).child(
            text("search-preview-title", title, 19. * u, 24. * u)
                .wrap()
                .max_lines(2),
        );
        if let Some(row) = row {
            if !row.description.is_empty() {
                panel = panel.child(
                    text(
                        "search-preview-description",
                        &row.description,
                        13. * u,
                        17. * u,
                    )
                    .wrap()
                    .max_lines(3),
                );
            }
            // Errors already fill the body below.
            if let Some(Ok(Prepared { metadata, .. })) = &self.preview.result
                && !metadata.is_empty()
            {
                panel = panel
                    .child(text("search-preview-file-meta", metadata, 10. * u, 13. * u).truncate());
            }
        } else {
            panel = panel.child(text(
                "search-preview-meta",
                "TarraGon aggregate results",
                10. * u,
                16. * u,
            ));
        }
        let body = rune::el()
            .key("preview-body")
            .w_full()
            .grow(1.)
            .min_h(0.)
            .center()
            .radius(13. * u);
        let fallback = rgb(0xb2cdff);
        panel.child(match &self.preview.result {
            Some(Ok(Prepared {
                body: Body::Picture(image),
                ..
            })) => styles::apply(&format!("{PANEL} picture.search-preview-picture"), body)
                .clip_rounded(13. * u)
                .child(
                    rune::el()
                        .role("img")
                        .label(format!("Preview of {title}"))
                        .w_full()
                        .h_full()
                        .pixels_fit(image, SurfaceFit::Fit),
                ),
            Some(Ok(Prepared {
                body: Body::Text { lines, widest },
                ..
            })) => styles::apply(
                &format!("{PANEL} scrolledwindow.search-preview-text-scroll"),
                body.border(1., styles::Rgba::TRANSPARENT.into()),
            )
            .clip_rounded(13. * u)
            .child(self.text_body(lines, *widest)),
            Some(Err(error)) => body.child(
                rune::col()
                    .key("preview-error")
                    .w_full()
                    .max_h_frac(1.)
                    .scroll(ScrollSpec::default())
                    .padding(12. * u)
                    .child(text("search-preview-error", error, 11. * u, 18. * u).wrap()),
            ),
            _ => body.child(
                match row.filter(|row| !row.icon.is_empty()) {
                    Some(row) => styles::foreign(
                        Some(&row.icon),
                        Icon::Loading,
                        &format!("{PANEL} image.search-preview-icon"),
                        72.,
                        fallback,
                    ),
                    None => styles::chrome(
                        if row.is_some() {
                            Icon::Loading
                        } else {
                            Icon::Search
                        },
                        PANEL,
                        ".search-preview-icon",
                        72.,
                        fallback,
                    ),
                }
                .el(),
            ),
        })
    }

    fn text_body(&self, lines: &Arc<[Line]>, widest: usize) -> El {
        let u = self.rem / 16.;
        let path = format!("{PANEL} textview.search-preview-text");
        let font = TextStyle {
            line_height: 16. * u,
            ..styles::font(&path, 11. * u)
        };
        let color = styles::foreground(&path, rgb(0xcdd6f4));
        let selection = styles::background(&format!("{path} selection"), rgba(0x7aa2f760));
        let line = move |line: &Line| {
            rune::text(line.text.clone())
                .font(font)
                .color(color.into())
                .color_spans_shared(line.colors.as_slice().into())
        };
        let rows = lines.clone();
        let widest = line(&lines[widest]).a11y_hidden();
        let covered = self.menu.is_some() || self.entry_menu.is_some();
        rune::col()
            // Another file starts at its top.
            .key(format!("preview-scroll-{}", self.preview.generation))
            .w_full()
            .h_full()
            .scroll_xy()
            .cursor(Cursor::Text)
            // The card keeps the focus on every other press.
            .on_any_press(move |_: &mut State, button, at: PointerEvent, tx| {
                let inside = (0. ..at.w).contains(&at.x) && (0. ..at.h).contains(&at.y);
                if button == PointerButton::Primary && inside && !covered {
                    tx.blur();
                }
            })
            .child(
                rune::col()
                    .min_w_frac(1.)
                    // The list lays out its visible rows only: this keeps it as wide as all of them.
                    .child(rune::row().h(0.).px(8. * u).opacity(0.).child(widest))
                    .child(
                        rune::col()
                            .key(TEXT)
                            .w_full()
                            .growth(GrowthSpec::default())
                            .selection_group(true)
                            .virtual_rows(
                                rows.len(),
                                16. * u,
                                |_: &State, i| Cow::Owned(format!("line-{i}")),
                                move |_: &State, i| {
                                    rune::row().w_full().h(16. * u).px(8. * u).child(
                                        line(&rows[i])
                                            .selectable(true)
                                            .selection_color(selection.into()),
                                    )
                                },
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_collapses_to_one_line_without_the_file_name() {
        let line = |fields: &[(&str, &str)]| {
            let fields: Vec<_> = fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            compact_metadata(&fields)
        };
        let text = [
            ("File", "oncall.go"),
            ("Type", "Text"),
            ("Size", "6.7 KiB"),
            ("Language", "Go"),
            ("Lines", "228"),
            ("Encoding", "UTF-8"),
        ];
        assert_eq!(line(&text), "Go · 228 lines · 6.7 KiB");
        let image = [
            ("File", "a.png"),
            ("Type", "Image"),
            ("Size", "2 MiB"),
            ("Resolution", "640 x 480"),
            ("Format", "PNG"),
        ];
        assert_eq!(line(&image), "Image · 640 x 480 · 2 MiB");
        assert_eq!(
            line(&[("File", "x.bin"), ("Type", "Binary"), ("Size", "1 KiB")]),
            "Binary · 1 KiB"
        );
    }

    #[test]
    fn textures_preserve_rgb_and_alpha_without_copying_row_padding() {
        let make = |alpha, stride, pixels| PreviewImage {
            width: 1,
            height: 2,
            alpha,
            stride,
            pixels,
        };
        for (image, expected) in [
            (
                make(false, 4, vec![12, 34, 56, 99, 1, 2, 3]),
                vec![12, 34, 56, 255, 1, 2, 3, 255],
            ),
            (
                make(true, 4, vec![12, 34, 56, 78, 1, 2, 3, 4]),
                vec![12, 34, 56, 78, 1, 2, 3, 4],
            ),
        ] {
            assert_eq!(texture(image).unwrap(), (1, 2, expected));
        }
        assert!(texture(make(false, 4, vec![0; 6])).is_err());
    }

    #[test]
    fn multiline_highlights_use_line_local_utf8_byte_offsets() {
        let lines = highlighted_lines(
            "µX\n🍋z\n",
            &[HighlightSpan {
                start: 1,
                end: 4,
                style: 2,
            }],
        );
        let range = |line: &Line| (line.colors[0].start, line.colors[0].end);
        assert_eq!(range(&lines[0]), (2, 3));
        assert_eq!(range(&lines[1]), (0, 4));
        assert!(lines[2].colors.is_empty());
    }
}
