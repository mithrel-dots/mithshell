//! Single-line entry using GPUI's native text service, following its `examples/input.rs`.

mod accessibility;

use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementInputHandler,
    EntityInputHandler, IntoElement, Keystroke, Modifiers, MouseButton, Pixels, Point, Role,
    ShapedLine, SharedString, TextAlign, TextRun, UTF16Selection, Window, anchored, canvas,
    deferred, div, fill, point, prelude::*, px, rems, rgb, size,
};

use super::{Icon, SearchView, menu, session::Change, styles};

const ENTRY: &str = "box.island-surface.search-content entry.tarragon-search";

#[derive(Clone, Default)]
struct Snapshot {
    text: String,
    anchor: usize,
    head: usize,
}

#[derive(Default)]
pub(super) struct Entry {
    pub text: String,
    anchor: usize,
    head: usize,
    pub marked: Option<Range<usize>>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// End of the last single-character insertion; the next one at this offset joins its undo step.
    typing_end: Option<usize>,
}

#[derive(Clone, Copy)]
enum Unit {
    Grapheme,
    Word,
}

fn word_cluster(cluster: &str) -> bool {
    cluster.chars().any(char::is_alphanumeric)
}

impl Unit {
    fn boundary<'a>(
        self,
        mut clusters: impl Iterator<Item = (usize, &'a str)>,
        edge: usize,
    ) -> usize {
        let stop = match self {
            Self::Grapheme => clusters.next(),
            // GtkEntry moves to a word end going forward and a word start going back.
            // Punctuation (including underscores and apostrophes) separates words.
            Self::Word => {
                let is_word = |(_, cluster): &(usize, &str)| word_cluster(cluster);
                clusters
                    .skip_while(|c| !is_word(c))
                    .take_while(is_word)
                    .last()
            }
        };
        stop.map_or(edge, |(offset, _)| offset)
    }
}

/// The run of same-class clusters (word or separator) around `at`, as GtkEntry's double-click selects.
pub(super) fn word_at(text: &str, at: usize) -> Range<usize> {
    let clusters: Vec<_> = text.grapheme_indices(true).collect();
    let Some(i) = clusters.iter().rposition(|(offset, _)| *offset <= at) else {
        return 0..0;
    };
    let class = word_cluster(clusters[i].1);
    let same = |j: usize| word_cluster(clusters[j].1) == class;
    let first = (0..i).rev().take_while(|&j| same(j)).last().unwrap_or(i);
    let last = (i + 1..clusters.len())
        .take_while(|&j| same(j))
        .last()
        .unwrap_or(i);
    clusters[first].0..clusters[last].0 + clusters[last].1.len()
}

fn byte_index(text: &str, mut utf16: usize) -> usize {
    for (index, ch) in text.char_indices() {
        if utf16 == 0 {
            return index;
        }
        utf16 = utf16.saturating_sub(ch.len_utf16());
    }
    text.len()
}

fn byte_range(text: &str, utf16: Range<usize>) -> Range<usize> {
    let start = byte_index(text, utf16.start);
    start..byte_index(text, utf16.end).max(start)
}

impl Entry {
    pub fn from_text(text: &str) -> Self {
        let mut entry = Self::default();
        entry.replace(None, text, false, None);
        entry.undo.clear();
        entry.typing_end = None;
        entry
    }

    /// Replace the whole text as one undoable step, caret at the end.
    pub(super) fn set_text(&mut self, text: &str) {
        self.typing_end = None;
        self.select_all();
        self.replace(None, text, false, None);
    }

    pub(super) fn select_all(&mut self) {
        self.anchor = 0;
        self.head = self.text.len();
    }

    pub(super) fn select(&mut self, range: Range<usize>) {
        self.anchor = range.start;
        self.head = range.end;
    }

    pub(super) fn selection(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    fn utf16_range(&self, bytes: Range<usize>) -> Range<usize> {
        self.text[..bytes.start].encode_utf16().count()
            ..self.text[..bytes.end].encode_utf16().count()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            anchor: self.anchor,
            head: self.head,
        }
    }

    pub(super) fn can_undo(&self, redo: bool) -> bool {
        !if redo { &self.redo } else { &self.undo }.is_empty()
    }

    /// Swap in the previous (or, for `redo`, the next) text state.
    fn undo(&mut self, redo: bool) -> bool {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some(state) = from.pop() else {
            return false;
        };
        to.push(Snapshot {
            text: std::mem::replace(&mut self.text, state.text),
            anchor: self.anchor,
            head: self.head,
        });
        (self.anchor, self.head) = (state.anchor, state.head);
        self.marked = None;
        self.typing_end = None;
        true
    }

    fn move_to(&mut self, offset: usize, extend: bool) {
        self.typing_end = None;
        self.head = offset;
        if !extend {
            self.anchor = offset;
        }
    }

    fn step(&mut self, right: bool, extend: bool, unit: Unit) {
        let selection = self.selection();
        let clusters = self.text.grapheme_indices(true);
        let index = if !extend && !selection.is_empty() {
            if right {
                selection.end
            } else {
                selection.start
            }
        } else if right {
            let ahead = clusters
                .map(|(i, s)| (i + s.len(), s))
                .skip_while(|(i, _)| *i <= self.head);
            unit.boundary(ahead, self.text.len())
        } else {
            unit.boundary(clusters.rev().skip_while(|(i, _)| *i >= self.head), 0)
        };
        self.move_to(index, extend);
    }

    fn replace(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: bool,
        selection: Option<Range<usize>>,
    ) -> bool {
        let bytes = range
            .map(|r| byte_range(&self.text, r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        let text = text.replace(['\r', '\n', '\t'], " ");
        let end = bytes.start + text.len();
        let marked = (mark && !text.is_empty()).then_some(bytes.start..end);
        let changed = self.text[bytes.clone()] != text || self.marked != marked;
        let typing = bytes.is_empty() && text.chars().count() == 1 && text != " ";
        // A composition is one undo step, recorded when it starts.
        if changed && self.marked.is_none() && !(typing && self.typing_end == Some(bytes.start)) {
            self.undo.push(self.snapshot());
        }
        if changed {
            self.redo.clear();
            self.typing_end = typing.then_some(bytes.start + text.len());
        }
        self.text.replace_range(bytes.clone(), &text);
        self.marked = marked;
        let selection = selection
            .map(|r| byte_range(&text, r))
            .unwrap_or(text.len()..text.len());
        self.anchor = bytes.start + selection.start;
        self.head = bytes.start + selection.end;
        changed
    }
}

pub(super) struct EntryLayout {
    line: ShapedLine,
    origin: Point<Pixels>,
    scroll: Pixels,
}

impl SearchView {
    fn text_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::latency::mark_keystroke();
        self.session.history.reset();
        self.schedule_query(window, cx);
    }

    pub(super) fn schedule_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scheduled = None;
        self.session.invalidate();
        if self.session.needs_query()
            && let Some(permit) = super::super::action_permit(cx)
        {
            let delay = self.session.dispatch_delay();
            if delay.is_zero() {
                self.session.dispatch(permit);
            } else {
                let generation = self.session.generation;
                self.scheduled = Some(cx.spawn(async move |view, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = view.update(cx, |view, cx| {
                        if permit.is_current()
                            && view.window.is_some()
                            && view.session.generation == generation
                        {
                            view.session.dispatch(permit);
                            cx.notify();
                        }
                    });
                }));
            }
        }
        self.apply(Change::Text, window, cx);
    }

    fn selection_changed(&self, window: &Window, cx: &mut Context<Self>) {
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
        if window.is_a11y_active() {
            // Publish the caret and selection before assistive technology reads them back.
            window.defer(cx, |window, cx| window.draw(cx).clear(cx));
        }
    }

    pub(super) fn undo(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        // During a composition the IME owns the preedit; swapping text under it would desync it.
        if !super::super::actions_blocked(cx)
            && self.session.connected()
            && self.session.page.entry.marked.is_none()
            && self.session.page.entry.undo(redo)
        {
            self.text_changed(window, cx);
        }
    }

    pub(super) fn copy_selection(
        &mut self,
        cut: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = &self.session.page.entry;
        if !entry.selection().is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                entry.text[entry.selection()].into(),
            ));
            if cut {
                self.replace_text_in_range(None, "", window, cx);
            }
        }
    }

    pub(super) fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            self.paste(item, window, cx);
        }
    }

    /// X11 and Wayland convention: the selected text is offered for middle-click paste.
    fn publish_primary(&self, cx: &mut Context<Self>) {
        let entry = &self.session.page.entry;
        if !entry.selection().is_empty() {
            cx.write_to_primary(ClipboardItem::new_string(
                entry.text[entry.selection()].into(),
            ));
        }
    }

    pub(super) fn edit_key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let entry = &mut self.session.page.entry;
        let mods = key.modifiers;
        let unit = if mods.control {
            Unit::Word
        } else {
            Unit::Grapheme
        };
        let copy = (key.key == "c" || key.key == "insert") && mods == Modifiers::control();
        let cut = (key.key == "x" && mods == Modifiers::control())
            || (key.key == "delete" && mods == Modifiers::shift());
        let paste = (key.key == "v" && mods == Modifiers::control())
            || (key.key == "insert" && mods == Modifiers::shift());
        match key.key.as_str() {
            "a" if mods == Modifiers::control() => entry.select_all(),
            "z" if mods == Modifiers::control() || mods == Modifiers::control_shift() => {
                self.undo(mods.shift, window, cx);
                return true;
            }
            _ if copy || cut => {
                self.copy_selection(cut, window, cx);
                return true;
            }
            _ if paste => {
                self.paste_clipboard(window, cx);
                return true;
            }
            "left" | "right" if mods.is_subset_of(&Modifiers::control_shift()) => {
                entry.step(key.key == "right", mods.shift, unit)
            }
            "home" if mods.is_subset_of(&Modifiers::control_shift()) => {
                entry.move_to(0, mods.shift)
            }
            "end" if mods.is_subset_of(&Modifiers::control_shift()) => {
                entry.move_to(entry.text.len(), mods.shift)
            }
            "backspace" | "delete" if mods.is_subset_of(&Modifiers::control_shift()) => {
                if entry.selection().is_empty() {
                    entry.step(key.key == "delete", true, unit);
                }
                self.replace_text_in_range(None, "", window, cx);
                return true;
            }
            _ => return false,
        }
        self.selection_changed(window, cx);
        true
    }

    pub(super) fn entry_field(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let connected = self.session.connected();
        let entry = div()
            .id("query")
            .role(Role::SearchInput)
            .aria_label("TarraGon search")
            .aria_placeholder(self.placeholder().to_owned())
            .track_focus(&self.focus)
            .when(window.is_a11y_active(), |field| {
                self.accessible_text(field, cx)
            })
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .when(connected, |e| {
                e.cursor(CursorStyle::IBeam)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                            window.focus(&view.focus, cx);
                            window.request_virtual_keyboard();
                            view.entry_menu = None;
                            view.selecting = event.click_count < 2;
                            view.point_cursor(event.position, event.modifiers.shift, window, cx);
                            // GtkEntry: double-click selects a word, triple-click everything.
                            let entry = &mut view.session.page.entry;
                            match event.click_count {
                                2 => entry.select(word_at(&entry.text, entry.head)),
                                3.. => entry.select_all(),
                                _ => return,
                            }
                            view.selection_changed(window, cx);
                            view.publish_primary(cx);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                            window.focus(&view.focus, cx);
                            view.entry_menu = Some(event.position);
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                            window.focus(&view.focus, cx);
                            view.point_cursor(event.position, false, window, cx);
                            if let Some(item) = cx.read_from_primary() {
                                view.paste(item, window, cx);
                            }
                        }),
                    )
            })
            .on_mouse_move(
                cx.listener(|view, event: &gpui::MouseMoveEvent, window, cx| {
                    if view.selecting && event.dragging() {
                        view.point_cursor(event.position, true, window, cx);
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if std::mem::take(&mut view.selecting) {
                        view.publish_primary(cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if std::mem::take(&mut view.selecting) {
                        view.publish_primary(cx);
                    }
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        if !super::super::actions_blocked(cx) && view.read(cx).session.connected() {
                            window.handle_input(
                                &view.read(cx).focus,
                                ElementInputHandler::new(bounds, view.clone()),
                                cx,
                            );
                            let editor = view.downgrade();
                            window.on_a11y_text_edit(
                                &view.read(cx).focus,
                                move |edit, window, cx| {
                                    editor
                                        .update(cx, |view, cx| {
                                            view.edit_accessible_text(edit, window, cx)
                                        })
                                        .unwrap_or(false)
                                },
                            );
                        }
                        view.update(cx, |view, cx| view.paint_entry(bounds, window, cx));
                    },
                )
                .w_full()
                .h(rems(24. / 16.)),
            );
        let tint = styles::foreground(cx, ENTRY, rgb(0xcac4d0));
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            // GtkSearchEntry puts about 8px between its icon and text.
            .gap(rems(8. / 16.))
            .h(rems(48. / 16.))
            .px(rems(14. / 16.))
            .border_1()
            .rounded(rems(19. / 16.))
            .text_base()
            .map(|d| {
                styles::apply(
                    cx,
                    if self.focus.is_focused(window) && connected {
                        "box.island-surface.search-content entry.tarragon-search:focus"
                    } else {
                        ENTRY
                    },
                    d,
                )
            })
            .when(!connected, |d| d.opacity(0.55))
            .child(styles::chrome(cx, Icon::Search, ENTRY, "", px(16.), tint))
            .child(entry)
            .when(connected && !self.session.page.entry.text.is_empty(), |d| {
                d.child(
                    div()
                        .id("clear-query")
                        .role(Role::Button)
                        .aria_label("Clear search")
                        .tab_index(2)
                        .cursor_pointer()
                        .focus_visible(|d| d.border_1().border_color(tint))
                        .child(styles::foreign(
                            cx,
                            Some("edit-clear-symbolic"),
                            Icon::Close,
                            "box.island-surface.search-content entry.tarragon-search image",
                            px(16.),
                            tint,
                        ))
                        .map(|d| {
                            super::on_activate(d, cx, |view, window, cx| {
                                view.replace_text_in_range(Some(0..usize::MAX), "", window, cx);
                            })
                        }),
                )
            })
    }

    /// GtkText's context menu, in the launcher's action-menu style.
    pub(super) fn entry_menu(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let at = self.entry_menu?;
        let entry = &self.session.page.entry;
        let editable = self.session.connected();
        let selected = !entry.selection().is_empty();
        type Action = fn(&mut SearchView, &mut Window, &mut Context<SearchView>);
        let items: [(&str, bool, Action); 5] = [
            ("Cut", editable && selected, |v, w, cx| {
                v.copy_selection(true, w, cx)
            }),
            ("Copy", selected, |v, w, cx| v.copy_selection(false, w, cx)),
            ("Paste", editable, Self::paste_clipboard),
            ("Select all", !entry.text.is_empty(), |v, w, cx| {
                v.session.page.entry.select_all();
                v.selection_changed(w, cx);
            }),
            ("Undo", editable && entry.can_undo(false), |v, w, cx| {
                v.undo(false, w, cx)
            }),
        ];
        let rem = window.rem_size();
        Some(deferred(
            anchored()
                .position(at)
                .snap_to_window_with_margin(rem * 0.5)
                .child(
                    div()
                        .id("entry-menu")
                        .occlude()
                        .role(Role::Menu)
                        .aria_label("Search field")
                        .w(rem * 10.)
                        .p(rems(5. / 16.))
                        .rounded_lg()
                        .shadow_lg()
                        .border_1()
                        .map(|d| styles::apply(cx, menu::MENU, d))
                        .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                            view.entry_menu = None;
                            cx.notify();
                        }))
                        .children(items.into_iter().map(|(label, enabled, action)| {
                            div()
                                .id(label)
                                .role(Role::MenuItem)
                                .aria_label(label)
                                .h_8()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .px_2()
                                .text_xs()
                                .map(|d| styles::apply(cx, menu::ITEM, d))
                                .child(label)
                                .map(|d| {
                                    if enabled {
                                        d.cursor_pointer()
                                            .hover(|d| {
                                                styles::apply(
                                                    cx,
                                                    &format!("{}:hover", menu::ITEM),
                                                    d,
                                                )
                                            })
                                            .map(|d| {
                                                super::on_activate(
                                                    d,
                                                    cx,
                                                    move |view, window, cx| {
                                                        view.entry_menu = None;
                                                        action(view, window, cx);
                                                        window.focus(&view.focus, cx);
                                                        cx.notify();
                                                    },
                                                )
                                            })
                                    } else {
                                        d.opacity(0.5)
                                    }
                                })
                        })),
                ),
        ))
    }

    fn placeholder(&self) -> &str {
        self.session
            .page
            .placeholder
            .as_deref()
            .unwrap_or(if self.session.has_parent() {
                ""
            } else {
                "Search apps, files, commands, and plugins"
            })
    }

    fn byte_at(&self, point: Point<Pixels>) -> Option<usize> {
        let entry = &self.session.page.entry;
        if entry.text.is_empty() {
            return Some(0);
        }
        let layout = self
            .layout
            .as_ref()
            .filter(|layout| layout.line.text.as_ref() == entry.text)?;
        Some(layout.line.closest_index_for_x(point.x - layout.origin.x))
    }

    fn point_cursor(
        &mut self,
        point: Point<Pixels>,
        extend: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(offset) = self.byte_at(point) {
            self.session.page.entry.move_to(offset, extend);
            self.selection_changed(window, cx);
        }
    }

    fn paint_entry(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let entry = &self.session.page.entry;
        let style = window.text_style();
        let (text, color) = if entry.text.is_empty() {
            (
                self.placeholder(),
                styles::foreground(
                    cx,
                    "box.island-surface.search-content entry.tarragon-search placeholder",
                    style.color.opacity(0.65).into(),
                )
                .into(),
            )
        } else {
            (entry.text.as_str(), style.color)
        };
        let run = TextRun {
            len: text.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            SharedString::from(text.to_owned()),
            style.font_size.to_pixels(window.rem_size()),
            &[run],
            None,
        );
        let cursor = line.x_for_index(entry.head);
        let old_scroll = self.layout.as_ref().map_or(px(0.), |layout| layout.scroll);
        let scroll = old_scroll
            .max(cursor + px(1.) - bounds.size.width)
            .min(cursor)
            .min((line.width() + px(1.) - bounds.size.width).max(px(0.)));
        let origin = point(bounds.left() - scroll, bounds.top());
        let x = |index| origin.x + line.x_for_index(index);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            let selection = entry.selection();
            if !selection.is_empty() {
                let (a, b) = (x(selection.start), x(selection.end));
                window.paint_quad(fill(
                    Bounds::from_corners(
                        point(a.min(b), bounds.top()),
                        point(a.max(b), bounds.bottom()),
                    ),
                    styles::background(
                        cx,
                        "box.island-surface.search-content entry.tarragon-search selection",
                        style.color.opacity(0.25).into(),
                    ),
                ));
            }
            if let Err(error) = line.paint(
                origin,
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            ) {
                log::debug!("painting launcher query: {error}");
            }
            if let Some(range) = &entry.marked {
                let (a, b) = (x(range.start), x(range.end));
                window.paint_quad(fill(
                    Bounds::from_corners(
                        point(a.min(b), bounds.bottom() - px(1.)),
                        point(a.max(b), bounds.bottom()),
                    ),
                    style.color,
                ));
            }
            if self.session.connected() && self.focus.is_focused(window) && selection.is_empty() {
                window.paint_quad(fill(
                    Bounds::new(
                        point(origin.x + cursor, origin.y),
                        size(px(1.), bounds.size.height),
                    ),
                    style.color,
                ));
            }
        });
        self.layout = Some(EntryLayout {
            line,
            origin,
            scroll,
        });
    }
}

impl EntityInputHandler for SearchView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let entry = &self.session.page.entry;
        let bytes = byte_range(&entry.text, range);
        *adjusted = Some(entry.utf16_range(bytes.clone()));
        Some(entry.text[bytes].into())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let entry = &self.session.page.entry;
        Some(UTF16Selection {
            range: entry.utf16_range(entry.selection()),
            reversed: entry.head < entry.anchor,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = &mut self.session.page.entry;
        let bytes = byte_range(&entry.text, range);
        entry.anchor = bytes.start;
        entry.head = bytes.end;
        self.selection_changed(window, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.session.page.entry.text.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let entry = &self.session.page.entry;
        entry.marked.clone().map(|r| entry.utf16_range(r))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if super::super::actions_blocked(cx) || !self.session.connected() {
            return;
        }
        if self.session.page.entry.marked.take().is_some() {
            self.text_changed(window, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if super::super::actions_blocked(cx) || !self.session.connected() {
            return;
        }
        if self.session.page.entry.replace(range, text, false, None) {
            self.text_changed(window, cx);
        } else {
            self.selection_changed(window, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if super::super::actions_blocked(cx) || !self.session.connected() {
            return;
        }
        if self
            .session
            .page
            .entry
            .replace(range, text, true, selection)
        {
            self.text_changed(window, cx);
        } else {
            self.selection_changed(window, cx);
        }
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let entry = &self.session.page.entry;
        let layout = self.layout.as_ref()?;
        // An IME can ask about a just-edited line before the next frame is shaped.
        if !entry.text.is_empty() && layout.line.text.as_ref() != entry.text {
            return Some(bounds);
        }
        let bytes = byte_range(&entry.text, range);
        let x =
            |i| (layout.origin.x + layout.line.x_for_index(i)).clamp(bounds.left(), bounds.right());
        let (a, b) = (x(bytes.start), x(bytes.end));
        Some(Bounds::from_corners(
            point(a.min(b), bounds.top()),
            point(a.max(b), bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.byte_at(point)?;
        Some(
            self.session.page.entry.text[..offset]
                .encode_utf16()
                .count(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ime_ranges_are_utf16_and_selection_is_relative_to_the_preedit() {
        let mut entry = Entry::from_text("A🙂Z");
        assert!(entry.replace(Some(1..3), "é🙂", true, Some(1..3)));
        assert_eq!(entry.text, "Aé🙂Z");
        assert_eq!(entry.marked, Some(1..7));
        assert_eq!(entry.utf16_range(entry.selection()), 2..4);
        assert_eq!(&entry.text[entry.selection()], "🙂");

        entry.replace(None, "漢", true, Some(99..100));
        assert_eq!(entry.utf16_range(entry.selection()), 2..2);
        entry.replace(None, "漢字", false, None);
        assert_eq!(entry.text, "A漢字Z");
        assert_eq!(entry.marked, None);
        assert_eq!(entry.utf16_range(entry.selection()), 3..3);
    }

    #[test]
    fn deletion_and_paste_preserve_single_line_unicode_boundaries() {
        let mut entry = Entry::from_text("漢\n🙂");
        assert_eq!(entry.text, "漢 🙂");
        entry.step(true, false, Unit::Grapheme);
        assert_eq!(entry.head, entry.text.len());
        entry.step(false, true, Unit::Grapheme);
        assert_eq!(&entry.text[entry.selection()], "🙂");
        entry.replace(None, "", false, None);
        assert_eq!(entry.text, "漢 ");
        assert_eq!(byte_range("🙂", 1..usize::MAX), 4..4);
        entry.move_to(0, false);
        entry.step(false, true, Unit::Grapheme);
        assert!(!entry.replace(None, "", false, None));
    }

    #[test]
    fn movement_and_deletion_keep_joined_clusters_intact_and_stop_at_word_ends() {
        let mut entry = Entry::from_text("cafe\u{301} 👩🏽‍💻 東京_one");
        entry.move_to(0, false);
        entry.step(true, true, Unit::Word);
        assert_eq!(&entry.text[entry.selection()], "cafe\u{301}");
        entry.step(true, false, Unit::Grapheme);
        entry.step(true, false, Unit::Grapheme);
        entry.step(true, true, Unit::Grapheme);
        assert_eq!(&entry.text[entry.selection()], "👩🏽‍💻");
        entry.replace(None, "", false, None);
        entry.step(true, true, Unit::Word);
        assert_eq!(&entry.text[entry.selection()], " 東京");
        entry.move_to(entry.text.len(), false);
        entry.step(false, true, Unit::Word);
        assert_eq!(&entry.text[entry.selection()], "one");
    }

    #[test]
    fn set_text_is_one_undo_step() {
        let mut entry = Entry::from_text("draft");
        entry.set_text("older query");
        assert_eq!((entry.text.as_str(), entry.head), ("older query", 11));
        assert!(entry.undo(false));
        assert_eq!(entry.text, "draft");
        assert!(entry.undo(true));
        assert_eq!(entry.text, "older query");
    }

    #[test]
    fn undo_groups_typing_and_redo_restores_the_selection() {
        let mut entry = Entry::from_text("");
        for c in ["h", "i", "!"] {
            entry.replace(None, c, false, None);
        }
        assert!(!entry.undo(true));
        assert!(entry.undo(false));
        assert_eq!(entry.text, "");
        assert!(!entry.undo(false));
        assert!(entry.undo(true));
        assert_eq!(entry.text, "hi!");
        entry.select_all();
        entry.replace(None, "x", false, None);
        assert!(entry.undo(false));
        assert_eq!(
            (entry.text.as_str(), &entry.text[entry.selection()]),
            ("hi!", "hi!")
        );
        // A composition is a single step, and moving the caret starts a new one.
        entry.move_to(3, false);
        entry.replace(None, "k", true, None);
        entry.replace(None, "か", false, None);
        entry.move_to(0, false);
        entry.replace(None, "a", false, None);
        assert!(entry.undo(false));
        assert!(entry.undo(false));
        assert_eq!(entry.text, "hi!");
    }

    #[test]
    fn double_click_selects_the_word_or_separator_run() {
        let text = "foo_bar  ürün";
        assert_eq!(&text[word_at(text, 1)], "foo");
        assert_eq!(&text[word_at(text, 3)], "_");
        assert_eq!(&text[word_at(text, 5)], "bar");
        assert_eq!(&text[word_at(text, 8)], "  ");
        assert_eq!(&text[word_at(text, text.len())], "ürün");
        assert_eq!(word_at("", 0), 0..0);
    }
}
