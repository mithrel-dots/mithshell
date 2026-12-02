//! Selected-file previews use the same coalescing decoder as GTK. Nothing on the
//! UI thread opens plugin-supplied paths or retains a full-resolution source.
use std::{
    collections::VecDeque,
    ops::Range,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use async_channel::Sender;
use gpui::{
    AnyElement, App, Context, CursorStyle, FocusHandle, Global, HighlightStyle,
    ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    RenderImage, Role, SharedString, StyledText, Task, WeakEntity, Window, div, img, prelude::*,
    px, rems, rgb, uniform_list,
};

use super::{Icon, SearchView, pane::Previewable, styles};
use crate::motion::Transition;
use crate::{
    preview::{
        self, HIGHLIGHT_NAMES, HighlightSpan, PreviewContent, PreviewData, PreviewImage,
        PreviewRequest,
    },
    tarragon::TarragonResult,
};

struct Loader {
    requests: Sender<PreviewRequest>,
    active: Option<WeakEntity<SearchView>>,
    waiting: VecDeque<(WeakEntity<SearchView>, PreviewRequest)>,
}
impl Global for Loader {}

impl Loader {
    fn submit(request: PreviewRequest, view: WeakEntity<SearchView>, cx: &mut App) -> bool {
        if !cx.has_global::<Self>() {
            let (events, incoming) = async_channel::bounded(1);
            let (requests, _) = preview::start_loader(events);
            cx.set_global(Self {
                requests,
                active: None,
                waiting: VecDeque::new(),
            });
            cx.spawn(async move |cx| {
                while let Ok(event) = incoming.recv().await {
                    let view = cx.update(|cx| {
                        let loader = cx.global_mut::<Self>();
                        let completed = loader.active.take();
                        loader.start_next();
                        completed
                    });
                    let Some(view) = view else { continue };
                    let accepts = |view: &SearchView| {
                        view.window.is_some() && view.preview.generation == event.generation
                    };
                    if !view.read_with(cx, |view, _| accepts(view)).unwrap_or(false) {
                        continue;
                    }
                    let result = cx
                        .background_executor()
                        .spawn(async move { event.result.and_then(prepare) })
                        .await;
                    let _ = view.update(cx, |view, cx| {
                        if accepts(view) {
                            view.preview.result = Some(result);
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
        let loader = cx.global_mut::<Self>();
        loader
            .waiting
            .retain(|(_, old)| old.monitor != request.monitor);
        loader.waiting.push_back((view, request));
        loader.start_next()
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

/// A mouse selection over the text preview, as (line, byte) ends.
#[derive(Clone, Copy)]
struct TextSelection {
    anchor: (usize, usize),
    head: (usize, usize),
    dragging: bool,
}

impl TextSelection {
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    /// The selected bytes of line `i`.
    fn within(&self, i: usize, len: usize) -> Range<usize> {
        let (start, end) = self.ordered();
        if i < start.0 || i > end.0 {
            return 0..0;
        }
        (if i == start.0 { start.1 } else { 0 })..(if i == end.0 { end.1 } else { len })
    }
}

/// `highlights` with `selected` painted over its background.
fn shade(
    highlights: &[(Range<usize>, HighlightStyle)],
    selected: Range<usize>,
    background: gpui::Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut cuts: Vec<usize> = [selected.start, selected.end]
        .into_iter()
        .chain(highlights.iter().flat_map(|(r, _)| [r.start, r.end]))
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .filter_map(|w| {
            let part = w[0]..w[1];
            let mut style = highlights
                .iter()
                .find(|(r, _)| r.start <= part.start && part.end <= r.end)
                .map(|(_, s)| *s);
            if selected.start <= part.start && part.end <= selected.end {
                style
                    .get_or_insert_with(HighlightStyle::default)
                    .background_color = Some(background);
            }
            style.map(|s| (part, s))
        })
        .collect()
}

pub(super) struct Preview {
    /// Focus for the text body only after a click there; the query keeps it otherwise.
    pub focus: FocusHandle,
    selection: Option<TextSelection>,
    key: Option<FileKey>,
    generation: u64,
    debounce: Option<Task<()>>,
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

impl Preview {
    pub fn new(cx: &Context<SearchView>) -> Self {
        let key = cx.entity_id().to_string();
        cx.on_release(move |view, cx| {
            if cx.has_global::<Loader>() {
                cx.global_mut::<Loader>()
                    .waiting
                    .retain(|(_, request)| request.monitor != key);
            }
            view.preview.clear(None, cx);
        })
        .detach();
        Self {
            focus: cx.focus_handle(),
            selection: None,
            key: None,
            generation: 0,
            debounce: None,
            result: None,
        }
    }

    fn lines(&self) -> Option<&Arc<[Line]>> {
        match &self.result {
            Some(Ok(Prepared {
                body: Body::Text { lines, .. },
                ..
            })) => Some(lines),
            _ => None,
        }
    }

    /// Start a selection at byte `at` of line `i`; double-click takes the word, triple-click the line.
    fn press(&mut self, i: usize, at: usize, event: &MouseDownEvent) {
        let Some(line) = self.lines().and_then(|lines| lines.get(i)) else {
            return;
        };
        let len = line.text.len();
        let (anchor, head) = match event.click_count {
            1 if event.modifiers.shift && self.selection.is_some() => {
                (self.selection.map_or((i, at), |s| s.anchor), (i, at))
            }
            1 => ((i, at), (i, at)),
            2 => {
                let word = super::input::word_at(&line.text, at);
                ((i, word.start), (i, word.end))
            }
            _ => ((i, 0), (i, len)),
        };
        self.selection = Some(TextSelection {
            anchor,
            head,
            dragging: event.click_count == 1,
        });
    }

    /// End a drag and offer the selection for middle-click paste.
    fn release(&mut self, cx: &mut App) {
        if let Some(s) = self.selection.as_mut().filter(|s| s.dragging) {
            s.dragging = false;
            if let Some(text) = self.selected_text() {
                cx.write_to_primary(gpui::ClipboardItem::new_string(text));
            }
        }
    }

    /// The selected text, lines joined by newlines.
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection?.ordered();
        let lines = self.lines()?;
        let mut text = String::new();
        for i in start.0..=end.0 {
            let line = lines.get(i)?;
            let range = self.selection?.within(i, line.text.len());
            if i > start.0 {
                text.push('\n');
            }
            text.push_str(line.text.get(range)?);
        }
        (!text.is_empty()).then_some(text)
    }

    pub fn select_all(&mut self) {
        if let Some(lines) = self.lines().filter(|l| !l.is_empty()) {
            self.selection = Some(TextSelection {
                anchor: (0, 0),
                head: (lines.len() - 1, lines[lines.len() - 1].text.len()),
                dragging: false,
            });
        }
    }

    fn clear(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.generation = self.generation.wrapping_add(1);
        self.selection = None;
        self.debounce = None;
        if let Some(Ok(Prepared {
            body: Body::Picture(image),
            ..
        })) = self.result.take()
        {
            cx.drop_image(image, window);
        }
    }
}

struct Prepared {
    metadata: String,
    body: Body,
}

enum Body {
    Picture(Arc<RenderImage>),
    Text { lines: Arc<[Line]>, widest: usize },
    Icon,
}

struct Line {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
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
            Body::Picture(texture(image)?)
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

fn texture(image: PreviewImage) -> Result<Arc<RenderImage>, String> {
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
    let mut bgra = Vec::with_capacity(
        width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(error)?,
    );
    for row in image.pixels.chunks(image.stride).take(height) {
        for pixel in row[..row_bytes].chunks_exact(channels) {
            bgra.extend([
                pixel[2],
                pixel[1],
                pixel[0],
                pixel.get(3).copied().unwrap_or(255),
            ]);
        }
    }
    let buffer = image::RgbaImage::from_raw(width as u32, height as u32, bgra).ok_or(error)?;
    Ok(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

fn highlight(style: usize) -> HighlightStyle {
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
    .into()
}

fn highlighted_lines(text: &str, spans: &[HighlightSpan]) -> Vec<Line> {
    // GTK's TextBuffer uses character offsets. GPUI highlights are per-line byte ranges.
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
            let mut highlights = Vec::new();
            while let Some((range, style)) = spans.peek() {
                if range.start >= end {
                    break;
                }
                if range.end > offset {
                    highlights.push((
                        range.start.saturating_sub(offset)..range.end.min(end) - offset,
                        *style,
                    ));
                }
                if range.end > end {
                    break;
                }
                spans.next();
            }
            offset = end + 1;
            Line {
                text: line.to_owned().into(),
                highlights,
            }
        })
        .collect()
}

impl SearchView {
    fn selected_result(&self) -> Option<&TarragonResult> {
        let page = &self.session.page;
        page.current()?.list.get(page.selected)
    }

    pub(super) fn sync_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        let physical = |n: f32| (n * window.scale_factor()).ceil().clamp(1., 2048.) as i32;
        let image_size = (
            physical(f32::from(viewport.width) * 0.5),
            physical(f32::from(viewport.height)),
        );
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
            return;
        }
        self.preview.clear(Some(window), cx);
        self.preview.key = key;
        let monitor = cx.entity_id().to_string();
        if cx.has_global::<Loader>() {
            cx.global_mut::<Loader>()
                .waiting
                .retain(|(_, request)| request.monitor != monitor);
        }
        let Some(key) = &self.preview.key else {
            return;
        };
        let path = &key.path;
        if !Path::new(path).is_absolute() || path.contains('\0') {
            self.preview.result = Some(Err("File preview requires a local absolute path".into()));
            return;
        }
        let request = PreviewRequest {
            monitor,
            generation: self.preview.generation,
            path: path.into(),
            image_size,
        };
        self.preview.debounce = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.window.is_some()
                    && view.preview.generation == request.generation
                    && !Loader::submit(request, cx.weak_entity(), cx)
                {
                    view.preview.result = Some(Err("Preview worker unavailable".into()));
                    cx.notify();
                }
            });
        }));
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

    /// Open the pane once content has loaded, close it after a settled debounce, and animate both.
    pub(super) fn sync_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        if let Some(open) = self.reveal.update(now, self.previewable()) {
            let transition = if open {
                Transition::ContainerExpand
            } else {
                Transition::ContainerCollapse
            };
            self.fade
                .retarget(f32::from(open), transition, !cx.reduce_motion());
            if let Some(relayout) = self.relayout.clone() {
                window.defer(cx, move |window, cx| relayout(open, window, cx));
            }
        }
        match self.reveal.collapse_at() {
            None => self.collapse = None,
            Some(at) if self.collapse.is_none() => {
                self.collapse = Some(cx.spawn(async move |view, cx| {
                    cx.background_executor()
                        .timer(at.saturating_duration_since(Instant::now()))
                        .await;
                    let _ = view.update(cx, |view, cx| {
                        view.collapse = None;
                        cx.notify();
                    });
                }));
            }
            Some(_) => {}
        }
        if self.fade.step() {
            window.request_animation_frame();
        }
    }

    pub(super) fn preview_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        const PANEL: &str = "box.island-surface.search-content box.search-preview";
        let row = self.selected_result();
        let title = row.map_or("Select a result", |r| {
            if r.label.is_empty() { &r.id } else { &r.label }
        });
        let mut panel = div()
            .id("file-preview")
            .track_focus(&self.preview.focus)
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| view.preview.release(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| view.preview.release(cx)),
            )
            .role(Role::Group)
            .aria_label("Selected result preview")
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .p(rems(14. / 16.))
            .gap(rems(9. / 16.))
            .rounded(rems(18. / 16.))
            .border_1()
            .map(|d| styles::apply(cx, PANEL, d))
            .child(
                div()
                    .line_clamp(2)
                    .text_size(rems(19. / 16.))
                    .line_height(rems(24. / 16.))
                    .map(|d| styles::apply(cx, &format!("{PANEL} label.search-preview-title"), d))
                    .child(title.to_owned()),
            );
        if let Some(row) = row {
            if !row.description.is_empty() {
                panel = panel.child(styles::apply(
                    cx,
                    &format!("{PANEL} label.search-preview-description"),
                    div()
                        .text_size(rems(13. / 16.))
                        .line_height(rems(17. / 16.))
                        .line_clamp(3)
                        .child(row.description.clone()),
                ));
            }
            // Errors already fill the body below.
            if let Some(Ok(Prepared { metadata, .. })) = &self.preview.result
                && !metadata.is_empty()
            {
                panel = panel.child(
                    div()
                        .truncate()
                        .text_size(rems(10. / 16.))
                        .line_height(rems(13. / 16.))
                        .map(|d| {
                            styles::apply(cx, &format!("{PANEL} label.search-preview-file-meta"), d)
                        })
                        .child(metadata.to_owned()),
                );
            }
        } else {
            panel = panel.child(styles::apply(
                cx,
                &format!("{PANEL} label.search-preview-meta"),
                div()
                    .text_size(rems(10. / 16.))
                    .child("TarraGon aggregate results"),
            ));
        }
        let body: AnyElement = match &self.preview.result {
            Some(Ok(Prepared {
                body: Body::Picture(image),
                ..
            })) => img(image.clone())
                .id("preview-picture")
                .role(Role::Image)
                .aria_label(format!("Preview of {title}"))
                .object_fit(ObjectFit::Contain)
                .size_full()
                .into_any_element(),
            Some(Ok(Prepared {
                body: Body::Text { lines, widest },
                ..
            })) => {
                let lines = lines.clone();
                let selection = self.preview.selection;
                uniform_list(
                    ("preview-text", self.preview.generation),
                    lines.len(),
                    cx.processor(move |_, range: Range<usize>, _, cx| {
                        range
                            .clone()
                            .zip(&lines[range])
                            .map(|(i, line)| {
                                let background = styles::background(
                                    cx,
                                    &format!("{PANEL} textview.search-preview-text selection"),
                                    gpui::rgba(0x7aa2f760),
                                )
                                .into();
                                let highlights = match selection {
                                    Some(s) if !s.within(i, line.text.len()).is_empty() => shade(
                                        &line.highlights,
                                        s.within(i, line.text.len()),
                                        background,
                                    ),
                                    _ => line.highlights.clone(),
                                };
                                let text =
                                    StyledText::new(line.text.clone()).with_highlights(highlights);
                                let layout = text.layout().clone();
                                let (down, drag) = (layout.clone(), layout);
                                let len = line.text.len();
                                div()
                                    .id(("preview-line", i))
                                    .cursor(CursorStyle::IBeam)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(
                                            move |view, event: &MouseDownEvent, window, cx| {
                                                window.focus(&view.preview.focus, cx);
                                                let at = down
                                                    .index_for_position(event.position)
                                                    .unwrap_or_else(|at| at)
                                                    .min(len);
                                                view.preview.press(i, at, event);
                                                cx.notify();
                                            },
                                        ),
                                    )
                                    .on_mouse_move(cx.listener(
                                        move |view, event: &MouseMoveEvent, _, cx| {
                                            if let Some(s) = view
                                                .preview
                                                .selection
                                                .as_mut()
                                                .filter(|s| s.dragging)
                                            {
                                                let at = drag
                                                    .index_for_position(event.position)
                                                    .unwrap_or_else(|at| at)
                                                    .min(len);
                                                s.head = (i, at);
                                                cx.notify();
                                            }
                                        },
                                    ))
                                    .px_2()
                                    .h_4()
                                    .text_size(rems(11. / 16.))
                                    .map(|d| {
                                        styles::apply(
                                            cx,
                                            &format!("{PANEL} textview.search-preview-text"),
                                            d,
                                        )
                                    })
                                    .whitespace_nowrap()
                                    .child(text)
                            })
                            .collect()
                    }),
                )
                .with_width_from_item(Some(*widest))
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .size_full()
                .into_any_element()
            }
            Some(Err(error)) => div()
                .id("preview-error")
                .w_full()
                .max_h_full()
                .overflow_y_scroll()
                .p_3()
                .text_size(rems(11. / 16.))
                .map(|d| styles::apply(cx, &format!("{PANEL} label.search-preview-error"), d))
                .child(error.clone())
                .into_any_element(),
            _ => match row.filter(|row| !row.icon.is_empty()) {
                Some(row) => styles::foreign(
                    cx,
                    Some(&row.icon),
                    Icon::Loading,
                    &format!("{PANEL} image.search-preview-icon"),
                    px(72.),
                    rgb(0xb2cdff),
                ),
                None => styles::chrome(
                    cx,
                    if row.is_some() {
                        Icon::Loading
                    } else {
                        Icon::Search
                    },
                    PANEL,
                    ".search-preview-icon",
                    px(72.),
                    rgb(0xb2cdff),
                ),
            }
            .into_any_element(),
        };
        panel.child(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded(rems(13. / 16.))
                .map(|d| match &self.preview.result {
                    Some(Ok(Prepared {
                        body: Body::Picture(_),
                        ..
                    })) => styles::apply(cx, &format!("{PANEL} picture.search-preview-picture"), d),
                    Some(Ok(Prepared {
                        body: Body::Text { .. },
                        ..
                    })) => styles::apply(
                        cx,
                        &format!("{PANEL} scrolledwindow.search-preview-text-scroll"),
                        d.border_1(),
                    ),
                    _ => d,
                })
                .child(body),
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
                vec![56, 34, 12, 255, 3, 2, 1, 255],
            ),
            (
                make(true, 4, vec![12, 34, 56, 78, 1, 2, 3, 4]),
                vec![56, 34, 12, 78, 3, 2, 1, 4],
            ),
        ] {
            assert_eq!(
                texture(image).unwrap().as_bytes(0),
                Some(expected.as_slice())
            );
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
        assert_eq!(lines[0].highlights[0].0, 2..3);
        assert_eq!(lines[1].highlights[0].0, 0..4);
        assert!(lines[2].highlights.is_empty());
    }

    #[test]
    fn selection_covers_whole_middle_lines_and_shades_over_highlights() {
        let s = TextSelection {
            anchor: (3, 2),
            head: (1, 4),
            dragging: false,
        };
        assert_eq!(
            (s.within(0, 9), s.within(1, 9), s.within(2, 7)),
            (0..0, 4..9, 0..7)
        );
        assert_eq!(s.within(3, 9), 0..2);
        let bold = HighlightStyle {
            font_weight: Some(gpui::FontWeight::BOLD),
            ..Default::default()
        };
        let shaded = shade(&[(0..4, bold)], 2..6, gpui::black());
        let ranges: Vec<_> = shaded.iter().map(|(r, _)| r.clone()).collect();
        assert_eq!(ranges, [0..2, 2..4, 4..6]);
        assert!(shaded[0].1.background_color.is_none() && shaded[1].1.font_weight.is_some());
        assert!(shaded[1].1.background_color.is_some() && shaded[2].1.font_weight.is_none());
    }
}
