//! The TarraGon launcher view: results, plugin inventory, previews, and
//! the dispatch/throttle pipeline feeding them.

use super::*;

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{Align, Orientation, glib};

use super::{IslandWindow, Metrics};
use crate::preview::{HIGHLIGHT_NAMES, PreviewContent, PreviewData};
use crate::tarragon::{
    Destination, Navigation, SearchChange, SearchInput, TarragonAction, TarragonPlugin,
    TarragonPluginState, TarragonSelection, TarragonSnapshot, TarragonStatus,
};

const SEARCH_RESULTS_MIN_WIDTH: i32 = 340;
const SEARCH_PREVIEW_MIN_WIDTH: i32 = 260;
const ROOT_PLACEHOLDER: &str = "Search apps, files, commands, and plugins";

pub(super) struct SavedView {
    destination: Option<Destination>,
    text: String,
    title: String,
    placeholder: Option<glib::GString>,
    submission: Option<u64>,
    snapshot: Option<TarragonSnapshot>,
    selected: Option<(String, String)>,
    scroll: f64,
}

/// Minimum spacing between dispatched queries.
///
/// This throttles on the leading edge: the first keystroke after an idle
/// period is sent immediately, and only a burst faster than this window (held
/// keys repeating, or a very fast typist) is coalesced. A trailing debounce
/// would instead tax every keystroke, which is pure cost given TarraGon
/// answers in well under a millisecond.
const SEARCH_THROTTLE: Duration = Duration::from_millis(16);
/// How long a selection must hold still before its file preview is loaded.
/// Previews can spawn ffprobe or ffmpegthumbnailer, so unlike a query they are
/// far too expensive to issue for every intermediate row.
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(80);

/// Ownership lasts only for this open launcher session. Tokens are unique even
/// across monitors and destroyed/recreated island windows.
#[derive(Clone, Copy)]
pub(super) struct PendingSelection {
    owner: u64,
    keep_open: bool,
}

impl PendingSelection {
    fn begin(slot: &Cell<Option<Self>>, connected: bool, keep_open: bool) -> Option<u64> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        if !connected || slot.get().is_some() {
            return None;
        }
        let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
        slot.set(Some(Self { owner, keep_open }));
        Some(owner)
    }

    fn complete(slot: &Cell<Option<Self>>, owner: u64) -> Option<bool> {
        let pending = slot.get().filter(|pending| pending.owner == owner)?;
        slot.set(None);
        Some(pending.keep_open)
    }
}

/// Oldest-first, in-memory query history for this launcher's lifetime.
#[derive(Default)]
pub(super) struct SearchHistory {
    entries: Vec<String>,
    cursor: Option<usize>,
    draft: String,
}

impl SearchHistory {
    fn record(&mut self, query: &str) {
        self.reset_navigation();
        if query.trim().is_empty() {
            return;
        }
        self.entries.retain(|entry| entry != query);
        self.entries.push(query.to_owned());
        if self.entries.len() > 100 {
            self.entries.remove(0);
        }
    }

    pub(super) fn reset_navigation(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    fn recall(&mut self, older: bool, current: &str) -> Option<String> {
        if older {
            let index = match self.cursor {
                Some(0) => return None,
                Some(index) => index - 1,
                None => {
                    let index = self.entries.len().checked_sub(1)?;
                    self.draft = current.to_owned();
                    index
                }
            };
            self.cursor = Some(index);
            Some(self.entries[index].clone())
        } else {
            let index = self.cursor? + 1;
            if index == self.entries.len() {
                self.cursor = None;
                Some(std::mem::take(&mut self.draft))
            } else {
                self.cursor = Some(index);
                Some(self.entries[index].clone())
            }
        }
    }
}

pub(super) struct SearchWidgets {
    pub(super) root: gtk::Box,
    pub(super) entry: gtk::SearchEntry,
    pub(super) results: gtk::ListBox,
    pub(super) status: gtk::Label,
    pub(super) title: gtk::Label,
    pub(super) back_button: gtk::Button,
    pub(super) reload_button: gtk::Button,
    pub(super) plugin_toggle: gtk::ToggleButton,
    pub(super) stack: gtk::Stack,
    pub(super) plugins: gtk::ListBox,
    pub(super) preview_stack: gtk::Stack,
    pub(super) preview_picture: gtk::Picture,
    pub(super) preview_icon: gtk::Box,
    pub(super) preview_title: gtk::Label,
    pub(super) preview_description: gtk::Label,
    pub(super) preview_file_meta: gtk::Label,
    pub(super) preview_meta: gtk::Label,
    pub(super) preview_text: gtk::TextView,
    pub(super) preview_text_scroll: gtk::ScrolledWindow,
    pub(super) preview_error: gtk::Label,
}

pub(super) fn search_view(metrics: Metrics) -> SearchWidgets {
    let root = gtk::Box::new(Orientation::Vertical, metrics.spacing(10));
    root.set_size_request(metrics.search_width, metrics.search_height);
    root.add_css_class("search-content");
    root.set_valign(Align::Start);

    let header = gtk::Box::new(Orientation::Horizontal, metrics.spacing(9));
    let back_button = icon::icon_button(Icon::Back, metrics.icons);
    back_button.add_css_class("close-button");
    back_button.set_tooltip_text(Some("Back to previous view"));
    back_button.set_sensitive(false);
    let entry = gtk::SearchEntry::new();
    entry.set_hexpand(true);
    entry.set_placeholder_text(Some(ROOT_PLACEHOLDER));
    entry.add_css_class("tarragon-search");
    let plugin_toggle = gtk::ToggleButton::with_label("PLUGINS");
    plugin_toggle.add_css_class("search-header-button");
    plugin_toggle.set_tooltip_text(Some("Show loaded TarraGon plugins"));
    let reload_button = icon::icon_button(Icon::Refresh, metrics.icons);
    reload_button.add_css_class("close-button");
    reload_button.add_css_class("search-reload-button");
    reload_button.set_tooltip_text(Some("Reload TarraGon configuration and plugins"));
    header.append(&back_button);
    let title = gtk::Label::new(None);
    title.set_visible(false);
    header.append(&title);
    header.append(&entry);
    header.append(&plugin_toggle);
    header.append(&reload_button);
    root.append(&header);

    let status = gtk::Label::new(Some("TARRAGON OFFLINE"));
    status.add_css_class("search-status");
    status.set_halign(Align::Start);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status.set_hexpand(true);
    let status_row = gtk::Box::new(Orientation::Horizontal, metrics.spacing(9));
    let history_hint = gtk::Label::new(Some("Alt+↑↓ History"));
    history_hint.add_css_class("search-status");
    history_hint.set_tooltip_text(Some(
        "Alt+↑: older query · Alt+↓: newer query or your draft",
    ));
    status_row.append(&status);
    status_row.append(&history_hint);
    root.append(&status_row);

    let results = gtk::ListBox::new();
    results.add_css_class("search-results");
    results.set_selection_mode(gtk::SelectionMode::Single);
    results.set_activate_on_single_click(true);
    results.set_vexpand(true);
    let results_scroller = gtk::ScrolledWindow::new();
    results_scroller.add_css_class("search-results-scroll");
    results_scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    results_scroller.set_vexpand(true);
    results_scroller.set_size_request(metrics.spacing(SEARCH_RESULTS_MIN_WIDTH), -1);
    results_scroller.set_child(Some(&results));

    let preview = gtk::Box::new(Orientation::Vertical, metrics.spacing(9));
    preview.add_css_class("search-preview");
    preview.set_size_request(metrics.spacing(SEARCH_PREVIEW_MIN_WIDTH), -1);
    let preview_title = gtk::Label::new(Some("Select a result"));
    preview_title.add_css_class("search-preview-title");
    preview_title.set_halign(Align::Start);
    preview_title.set_wrap(true);
    preview_title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    let preview_description = gtk::Label::new(None);
    preview_description.add_css_class("search-preview-description");
    preview_description.set_halign(Align::Start);
    preview_description.set_wrap(true);
    preview_description.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    preview_description.set_lines(3);
    let preview_file_meta = gtk::Label::new(None);
    preview_file_meta.add_css_class("search-preview-file-meta");
    preview_file_meta.set_halign(Align::Start);
    preview_file_meta.set_wrap(true);
    let preview_meta = gtk::Label::new(Some("TarraGon aggregate results"));
    preview_meta.add_css_class("search-preview-meta");
    preview_meta.set_halign(Align::Start);
    preview_meta.set_wrap(true);
    preview.append(&preview_title);
    preview.append(&preview_description);
    preview.append(&preview_file_meta);
    preview.append(&preview_meta);

    let preview_stack = gtk::Stack::new();
    preview_stack.set_vhomogeneous(false);
    preview_stack.set_vexpand(true);
    preview_stack.set_size_request(-1, metrics.spacing(190));
    let preview_picture = gtk::Picture::new();
    preview_picture.set_content_fit(gtk::ContentFit::Contain);
    preview_picture.add_css_class("search-preview-picture");
    // A slot rather than a widget: the preview alternates between one of our
    // own glyphs and an image named by TarraGon, and those cannot be the same
    // widget type. The CSS class lives on the slot so the size and color rules
    // inherit down to whichever child is currently in it.
    let preview_icon = gtk::Box::new(Orientation::Vertical, 0);
    preview_icon.add_css_class("search-preview-icon");
    preview_icon.set_halign(Align::Center);
    preview_icon.set_valign(Align::Center);
    set_preview_chrome_icon(&preview_icon, Icon::Search, metrics.icons);
    let preview_text = gtk::TextView::new();
    preview_text.add_css_class("search-preview-text");
    preview_text.set_editable(false);
    preview_text.set_cursor_visible(false);
    preview_text.set_monospace(true);
    preview_text.set_wrap_mode(gtk::WrapMode::None);
    preview_text.set_left_margin(metrics.spacing(9));
    preview_text.set_right_margin(metrics.spacing(9));
    preview_text.set_top_margin(metrics.spacing(8));
    preview_text.set_bottom_margin(metrics.spacing(8));
    let preview_text_scroll = gtk::ScrolledWindow::new();
    preview_text_scroll.add_css_class("search-preview-text-scroll");
    preview_text_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    preview_text_scroll.set_child(Some(&preview_text));
    let preview_error = gtk::Label::new(None);
    preview_error.add_css_class("search-preview-error");
    preview_error.set_wrap(true);
    preview_error.set_halign(Align::Center);
    preview_error.set_valign(Align::Center);
    preview_stack.add_named(&preview_picture, Some("picture"));
    preview_stack.add_named(&preview_icon, Some("icon"));
    preview_stack.add_named(&preview_text_scroll, Some("text"));
    preview_stack.add_named(&preview_error, Some("error"));
    preview_stack.set_visible_child_name("icon");
    preview.append(&preview_stack);

    let result_page = gtk::Box::new(Orientation::Horizontal, metrics.spacing(12));
    results_scroller.set_hexpand(true);
    result_page.append(&results_scroller);
    result_page.append(&preview);

    let plugins = gtk::ListBox::new();
    plugins.add_css_class("plugin-list");
    plugins.set_selection_mode(gtk::SelectionMode::None);
    let plugin_scroller = gtk::ScrolledWindow::new();
    plugin_scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    plugin_scroller.set_vexpand(true);
    plugin_scroller.set_child(Some(&plugins));

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(160);
    stack.set_vexpand(true);
    stack.add_named(&result_page, Some("results"));
    stack.add_named(&plugin_scroller, Some("plugins"));
    stack.set_visible_child_name("results");
    root.append(&stack);

    SearchWidgets {
        root,
        entry,
        results,
        status,
        title,
        back_button,
        reload_button,
        plugin_toggle,
        stack,
        plugins,
        preview_stack,
        preview_picture,
        preview_icon,
        preview_title,
        preview_description,
        preview_file_meta,
        preview_meta,
        preview_text,
        preview_text_scroll,
        preview_error,
    }
}

/// Swaps the single child of a preview icon slot.
fn replace_slot_child(slot: &gtk::Box, child: &impl IsA<gtk::Widget>) {
    super::clear_box(slot);
    slot.append(child);
}

/// Shows one of mithshell's own icons in the preview slot.
fn set_preview_chrome_icon(slot: &gtk::Box, icon: Icon, style: IconStyle) {
    replace_slot_child(slot, &icon::icon_widget(icon, style));
}

/// Shows an icon named by TarraGon in the preview slot.
fn set_preview_foreign_icon(slot: &gtk::Box, name: &str) {
    replace_slot_child(slot, &icon::foreign_image(Some(name), Icon::Loading));
}

fn search_result_row(
    result: &crate::tarragon::TarragonResult,
    metrics: Metrics,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("search-result");
    let content = gtk::Box::new(Orientation::Horizontal, metrics.spacing(10));

    let icon = icon::foreign_image(Some(result.icon.as_str()), Icon::Search);
    icon.add_css_class("search-result-icon");
    icon.set_valign(Align::Center);
    content.append(&icon);

    let text = gtk::Box::new(Orientation::Vertical, 0);
    text.set_hexpand(true);
    let label = gtk::Label::new(Some(if result.label.is_empty() {
        &result.id
    } else {
        &result.label
    }));
    label.add_css_class("search-result-title");
    label.set_halign(Align::Start);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let description = gtk::Label::new(Some(&result.description));
    description.add_css_class("search-result-description");
    description.set_halign(Align::Start);
    description.set_ellipsize(gtk::pango::EllipsizeMode::End);
    description.set_visible(!result.description.is_empty());
    text.append(&label);
    text.append(&description);
    content.append(&text);

    let source = if result.category.is_empty() {
        result.plugin.as_str()
    } else {
        result.category.as_str()
    };
    let plugin = gtk::Label::new(Some(source));
    plugin.add_css_class("search-result-plugin");
    plugin.set_valign(Align::Center);
    content.append(&plugin);
    row.set_child(Some(&content));
    row
}

fn plugin_status_row(
    plugin: &TarragonPlugin,
    query: Option<&TarragonPluginState>,
    metrics: Metrics,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("plugin-row");
    let content = gtk::Box::new(Orientation::Horizontal, metrics.spacing(11));
    let icon = icon::foreign_image(Some(plugin.icon.as_str()), Icon::Addon);
    icon.add_css_class("plugin-icon");
    content.append(&icon);

    let details = gtk::Box::new(Orientation::Vertical, metrics.spacing(2));
    details.set_hexpand(true);
    let name = gtk::Label::new(Some(&plugin.name));
    name.add_css_class("plugin-name");
    name.set_halign(Align::Start);
    let description = gtk::Label::new(Some(&plugin.description));
    description.add_css_class("plugin-description");
    description.set_halign(Align::Start);
    description.set_ellipsize(gtk::pango::EllipsizeMode::End);
    description.set_visible(!plugin.description.is_empty());
    let mut metadata = vec![plugin.lifecycle.clone()];
    if !plugin.prefix.is_empty() {
        metadata.push(format!("prefix {}", plugin.prefix));
    }
    if plugin.require_prefix {
        metadata.push("prefix required".into());
    }
    if plugin.provides_general_suggestions {
        metadata.push("general".into());
    }
    if !plugin.source.is_empty() {
        metadata.push(plugin.source.clone());
    }
    if !plugin.capabilities.is_empty() {
        metadata.push(plugin.capabilities.join(", "));
    }
    let metadata = gtk::Label::new(Some(&metadata.join("  //  ")));
    metadata.add_css_class("plugin-metadata");
    metadata.set_halign(Align::Start);
    metadata.set_ellipsize(gtk::pango::EllipsizeMode::End);
    details.append(&name);
    details.append(&description);
    details.append(&metadata);
    content.append(&details);

    let availability = if !plugin.enabled {
        "DISABLED".to_owned()
    } else if let Some(query) = query {
        match query.state.as_str() {
            "pending" => "PENDING".into(),
            "done" => format!("{} RESULTS  //  {:.1} MS", query.count, query.elapsed_ms),
            "empty" => format!("EMPTY  //  {:.1} MS", query.elapsed_ms),
            "error" => {
                if query.error.is_empty() {
                    "ERROR".into()
                } else {
                    format!("ERROR  //  {}", query.error)
                }
            }
            state => state.to_uppercase(),
        }
    } else if plugin.lifecycle == "on_call" {
        "ON CALL".into()
    } else if plugin.connected {
        "CONNECTED".into()
    } else if plugin.lifecycle == "on_demand_persistent" {
        "IDLE".into()
    } else {
        "DISCONNECTED".into()
    };
    let state = gtk::Label::new(Some(&availability));
    state.add_css_class("plugin-state");
    if query.is_some_and(|query| query.state == "error") || !plugin.enabled {
        state.add_css_class("error");
    } else if plugin.connected || plugin.lifecycle == "on_call" {
        state.add_css_class("available");
    }
    state.set_valign(Align::Center);
    state.set_max_width_chars(30);
    state.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&state);
    row.set_child(Some(&content));
    row
}

fn format_preview_metadata(metadata: &[(String, String)]) -> String {
    metadata
        .chunks(2)
        .map(|fields| {
            fields
                .iter()
                .map(|(name, value)| format!("{} {}", name.to_uppercase(), value))
                .collect::<Vec<_>>()
                .join("  //  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn highlight_color(name: &str) -> &'static str {
    match name.split('.').next().unwrap_or(name) {
        "comment" => "#7f849c",
        "keyword" | "conditional" | "exception" => "#cba6f7",
        "string" => "#a6e3a1",
        "number" | "boolean" | "constant" => "#fab387",
        "function" | "method" | "constructor" => "#89b4fa",
        "type" | "module" | "namespace" => "#f9e2af",
        "property" | "attribute" => "#94e2d5",
        "tag" | "label" => "#f38ba8",
        "operator" | "punctuation" => "#bac2de",
        _ => "#cdd6f4",
    }
}

impl IslandWindow {
    /// Moves the modern launcher widget between its independent scroller and
    /// the shared logical canvas, whose allocation stays fixed across views.
    pub(super) fn ensure_integrated_search_host(&self) {
        let shared_canvas = scrolled_window_contains(&self.surface, &self.content);
        if !shared_canvas {
            return;
        }
        mount_integrated_search(
            &self.search_surface,
            &self.content,
            &self.search,
            self.metrics.search_width,
            self.metrics.search_height,
            (self.metrics.window_width - self.metrics.search_width) / 2,
            // `apply_geometry` moves the shared surface to search_y already;
            // this coordinate is local to that surface.
            0,
        );
    }

    pub(super) fn restore_integrated_search_host(&self) {
        if self
            .search
            .parent()
            .is_some_and(|parent| parent == self.content.clone().upcast::<gtk::Widget>())
        {
            restore_independent_search(&self.search_surface, &self.content, &self.search);
            if self.search_open.get()
                && self.launcher_presentation == crate::config::LauncherPresentation::Integrated
            {
                self.search_focus_pending.set(true);
            }
        }
    }

    pub(super) fn schedule_integrated_search_focus(self: &Rc<Self>) {
        self.schedule_search_entry_focus();
    }

    pub(super) fn schedule_search_entry_focus(self: &Rc<Self>) {
        let generation = self.search_focus_generation.get().wrapping_add(1);
        self.search_focus_generation.set(generation);
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(island) = weak.upgrade() else {
                return;
            };
            if island.search_focus_generation.get() != generation || !island.search_open.get() {
                return;
            }
            if island.launcher_presentation == crate::config::LauncherPresentation::Integrated {
                if island.current_view.get() != View::Search {
                    return;
                }
                let content = island.content.clone();
                let window = island.focus_root.borrow().clone();
                let _ = focus_integrated_search_entry(
                    &island.search_entry,
                    &island.search,
                    &content,
                    &window,
                );
            } else if island.search_window.is_visible() {
                island.search_entry.grab_focus();
            }
        });
    }

    pub fn update_tarragon_connection(&self, connected: bool, message: Option<&str>) {
        self.search_connected.set(connected);
        self.search_entry.set_sensitive(connected);
        self.search_plugin_toggle.set_sensitive(connected);
        self.search_results.set_sensitive(connected);
        if connected {
            self.search_status.set_label("READY  //  TYPE TO SEARCH");
        } else {
            self.search_selection.set(None);
            for view in self.search_parents.borrow_mut().iter_mut() {
                view.snapshot = None;
            }
            self.clear_query_results();
            self.search_status
                .set_label(message.unwrap_or("TARRAGON OFFLINE"));
        }
    }

    pub fn update_tarragon_results(self: &Rc<Self>, snapshot: &TarragonSnapshot) {
        if let Some(parent) = self
            .search_parents
            .borrow_mut()
            .iter_mut()
            .find(|v| v.submission == Some(snapshot.submission))
        {
            parent.snapshot = Some(snapshot.clone());
            return;
        }
        if !self.search_open.get()
            || self.search_dispatched.get() != Some(snapshot.submission)
            || self.search_entry.text().as_str() != snapshot.input
        {
            return;
        }
        let selected_index = self
            .search_results
            .selected_row()
            .map_or(0, |row| row.index());
        *self.search_snapshot.borrow_mut() = Some(snapshot.clone());
        clear_list_box(&self.search_results);

        for result in &snapshot.list {
            let row = search_result_row(result, self.metrics);
            let click = gtk::GestureClick::new();
            click.set_button(gtk::gdk::BUTTON_SECONDARY);
            let weak = Rc::downgrade(self);
            let row_for_handler = row.downgrade();
            click.connect_pressed(move |_, _, _, _| {
                if let Some(island) = weak.upgrade()
                    && let Some(row_for_handler) = row_for_handler.upgrade()
                {
                    island.search_results.select_row(Some(&row_for_handler));
                    island.open_search_actions(row_for_handler.index(), &row_for_handler);
                }
            });
            row.add_controller(click);
            self.search_results.append(&row);
        }
        let selected_index = selected_index.min(snapshot.list.len().saturating_sub(1) as i32);
        if let Some(row) = self.search_results.row_at_index(selected_index) {
            self.search_results.select_row(Some(&row));
        } else {
            self.clear_search_preview();
        }

        let pending = snapshot
            .plugins
            .values()
            .filter(|plugin| plugin.state == "pending")
            .count();
        let errors = snapshot
            .plugins
            .values()
            .filter(|plugin| plugin.state == "error")
            .count();
        let completed = snapshot.plugins.len().saturating_sub(pending);
        let elapsed = snapshot
            .plugins
            .values()
            .map(|plugin| plugin.elapsed_ms)
            .fold(0.0, f64::max);
        let mut status = format!(
            "{} RESULTS  //  {completed}/{} PLUGINS",
            snapshot.list.len(),
            snapshot.plugins.len()
        );
        if pending > 0 {
            status.push_str(&format!("  //  {pending} PENDING"));
        }
        if errors > 0 {
            status.push_str(&format!("  //  {errors} ERRORS"));
        }
        if pending == 0 && elapsed > 0.0 {
            status.push_str(&format!("  //  {elapsed:.1} MS"));
        }
        if snapshot.list.is_empty() && pending == 0 {
            status = format!("NO RESULTS  //  {completed} PLUGINS COMPLETE");
        }
        self.search_status.set_label(&status);
        self.render_plugin_list();
        crate::latency::mark_build();
    }

    pub fn update_tarragon_status(self: &Rc<Self>, status: &TarragonStatus) {
        *self.search_backend_status.borrow_mut() = Some(status.clone());
        self.render_plugin_list();
        if self.search_plugin_toggle.is_active() {
            self.show_plugin_summary();
        } else if self.search_open.get() {
            let snapshot = self.search_snapshot.borrow().clone();
            if let Some(snapshot) = snapshot {
                self.update_tarragon_results(&snapshot);
            } else {
                self.search_status.set_label("READY  //  TYPE TO SEARCH");
            }
        }
    }

    pub fn update_tarragon_reload(&self, success: bool, message: &str) {
        if self.search_open.get() {
            self.search_status.set_label(if success {
                "TARRAGON RELOADED  //  REFRESHING STATUS"
            } else {
                message
            });
        }
    }

    fn clear_query_results(&self) {
        self.search_snapshot.borrow_mut().take();
        clear_list_box(&self.search_results);
        self.clear_search_preview();
    }

    pub fn update_query_error(&self, submission: u64, message: &str) {
        if let Some(view) = self
            .search_parents
            .borrow_mut()
            .iter_mut()
            .find(|v| v.submission == Some(submission))
        {
            view.snapshot = None;
        }
        if self.search_dispatched.get() == Some(submission) {
            self.clear_query_results();
            self.render_plugin_list();
            self.search_status.set_label(message);
        }
    }

    pub fn owns_tarragon_selection(&self, owner: u64) -> bool {
        self.search_selection
            .get()
            .is_some_and(|pending| pending.owner == owner)
    }

    pub fn update_action_progress(&self, owner: u64, message: &str) {
        if self.owns_tarragon_selection(owner) {
            self.search_status.set_label(message);
        }
    }

    pub fn update_tarragon_selection(
        self: &Rc<Self>,
        owner: u64,
        success: bool,
        message: &str,
        next: Option<Navigation>,
    ) {
        let Some(keep_open) = PendingSelection::complete(&self.search_selection, owner) else {
            return;
        };
        if success && let Some(next) = next {
            match next {
                Navigation::Open {
                    issuer,
                    mut destination,
                    title,
                    placeholder,
                } => {
                    destination.issuer = issuer;
                    self.open_destination(destination, title.as_deref(), placeholder.as_deref());
                }
                Navigation::Back => {
                    self.search_back();
                }
            }
        } else if success && !keep_open && self.search_open.get() {
            self.close();
        } else if self.search_open.get() {
            self.search_status.set_label(message);
        }
    }

    pub(super) fn render_plugin_list(&self) {
        // The plugin pane is a separate stack page. Rebuilding roughly seven
        // widgets per plugin on every streamed snapshot is invisible work when
        // the pane is not on screen, and TarraGon sends one snapshot per plugin
        // completion.
        if !self.search_open.get() || !self.search_plugin_toggle.is_active() {
            return;
        }
        clear_list_box(&self.search_plugins);
        let status = self.search_backend_status.borrow();
        let Some(status) = status.as_ref() else {
            return;
        };
        let snapshot = self.search_snapshot.borrow();
        for plugin in &status.plugins {
            let query_state = snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.plugins.get(&plugin.name));
            self.search_plugins
                .append(&plugin_status_row(plugin, query_state, self.metrics));
        }
    }

    pub(super) fn show_plugin_summary(&self) {
        let status = self.search_backend_status.borrow();
        let Some(status) = status.as_ref() else {
            self.search_status.set_label("LOADING PLUGIN STATUS");
            return;
        };
        let enabled = status
            .plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .count();
        let on_call = status
            .plugins
            .iter()
            .filter(|plugin| plugin.enabled && plugin.lifecycle == "on_call")
            .count();
        self.search_status.set_label(&format!(
            "{} DISCOVERED  //  {enabled} ENABLED  //  {} CONNECTED  //  {on_call} ON CALL",
            status.plugins.len(),
            status.connected.len()
        ));
    }

    pub(super) fn clear_search_preview(&self) {
        self.search_preview_key.borrow_mut().take();
        self.preview_generation
            .set(self.preview_generation.get().wrapping_add(1));
        self.search_preview_stack.set_visible_child_name("icon");
        set_preview_chrome_icon(&self.search_preview_icon, Icon::Search, self.metrics.icons);
        self.search_preview_picture
            .set_paintable(None::<&gtk::gdk::Paintable>);
        self.search_preview_text.buffer().set_text("");
        self.search_preview_file_meta.set_label("");
        self.search_preview_error.set_label("");
        self.search_preview_title.set_label("Select a result");
        self.search_preview_description.set_label("");
        self.search_preview_meta
            .set_label("TarraGon aggregate results");
    }

    pub(super) fn update_search_preview(self: &Rc<Self>, index: i32) {
        let Some(result) = self
            .search_snapshot
            .borrow()
            .as_ref()
            .and_then(|snapshot| snapshot.list.get(index.max(0) as usize))
            .cloned()
        else {
            self.clear_search_preview();
            return;
        };

        let title = if result.label.is_empty() {
            &result.id
        } else {
            &result.label
        };
        self.search_preview_title.set_label(title);
        self.search_preview_description
            .set_label(&result.description);
        self.search_preview_description
            .set_visible(!result.description.is_empty());

        let preview_key = format!("{}\0{}\0{}", result.plugin, result.id, result.preview_path);
        let old_key = self.search_preview_key.replace(Some(preview_key.clone()));
        let preview_changed = old_key.as_deref() != Some(preview_key.as_str());

        let category = if result.category.is_empty() {
            "uncategorized"
        } else {
            &result.category
        };
        let mut meta = format!(
            "{}  //  {}\nSCORE {:.3}  //  FRECENCY {:.3}",
            result.plugin, category, result.score, result.frecency_score
        );
        if !result.preview_path.is_empty() {
            meta.push_str(&format!("\n{}", result.preview_path));
        }
        self.search_preview_meta.set_label(&meta);
        if preview_changed {
            self.search_preview_picture
                .set_paintable(None::<&gtk::gdk::Paintable>);
            self.search_preview_text.buffer().set_text("");
            self.search_preview_error.set_label("");
            if result.icon.is_empty() {
                set_preview_chrome_icon(
                    &self.search_preview_icon,
                    Icon::Loading,
                    self.metrics.icons,
                );
            } else {
                set_preview_foreign_icon(&self.search_preview_icon, &result.icon);
            }
            self.search_preview_stack.set_visible_child_name("icon");
            let generation = self.preview_generation.get().wrapping_add(1);
            self.preview_generation.set(generation);
            if result.preview_path.is_empty() {
                self.search_preview_file_meta.set_label("NO FILE PREVIEW");
            } else {
                self.search_preview_file_meta
                    .set_label("LOADING FILE METADATA");
                // Held arrow keys walk the list faster than a preview can be
                // produced, so wait out the burst before touching the disk.
                let weak = Rc::downgrade(self);
                let path = result.preview_path.clone();
                glib::timeout_add_local_once(PREVIEW_DEBOUNCE, move || {
                    if let Some(island) = weak.upgrade()
                        && island.search_open.get()
                        && island.preview_generation.get() == generation
                    {
                        // Decode at the panel's display resolution, including
                        // output scaling, rather than retaining the source.
                        let scale = island.search_preview_stack.scale_factor();
                        let size = (
                            island
                                .search_preview_stack
                                .width()
                                .max(island.metrics.spacing(SEARCH_PREVIEW_MIN_WIDTH))
                                * scale,
                            island
                                .search_preview_stack
                                .height()
                                .max(island.metrics.spacing(190))
                                * scale,
                        );
                        (island.actions.load_preview)(generation, path, size);
                    }
                });
            }
        }
    }

    /// Shows the selected result's non-default actions in a transient menu.
    /// Keeping the popover outside the preview layout leaves the preview's
    /// vertical space available for the actual file content.
    pub(super) fn open_search_actions(self: &Rc<Self>, index: i32, anchor: &impl IsA<gtk::Widget>) {
        let snapshot = self.search_snapshot.borrow();
        let Some(snapshot) = snapshot.as_ref() else {
            return;
        };
        let Some(result) = snapshot.list.get(index.max(0) as usize) else {
            return;
        };
        let default = result.default_action();
        let alternatives: Vec<_> = result
            .actions
            .iter()
            .filter(|action| !action.name.is_empty() && default != Some(*action))
            .cloned()
            .collect();
        if alternatives.is_empty() {
            return;
        }

        let popover = gtk::Popover::new();
        popover.set_parent(anchor);
        popover.add_css_class("search-action-menu");
        popover.set_position(gtk::PositionType::Bottom);
        popover.set_has_arrow(false);
        popover.set_autohide(true);

        let menu = gtk::Box::new(Orientation::Vertical, 2);
        menu.add_css_class("search-action-menu-list");
        for action in alternatives {
            let label = if action.description.is_empty() {
                action.name.clone()
            } else {
                action.description.clone()
            };
            let button = gtk::Button::new();
            button.add_css_class("search-action-menu-item");
            button.set_has_frame(false);
            let text = gtk::Label::new(Some(&label));
            text.set_halign(Align::Start);
            text.set_xalign(0.0);
            button.set_child(Some(&text));
            let weak = Rc::downgrade(self);
            let query_id = snapshot.query_id.clone();
            let identity = (result.plugin.clone(), result.id.clone());
            button.connect_clicked(move |_| {
                if let Some(island) = weak.upgrade() {
                    let index = island
                        .search_snapshot
                        .borrow()
                        .as_ref()
                        .filter(|s| s.query_id == query_id)
                        .and_then(|s| {
                            s.list.iter().position(|r| {
                                r.plugin == identity.0
                                    && r.id == identity.1
                                    && r.actions.contains(&action)
                            })
                        });
                    if let Some(index) = index {
                        island.execute_search_action(index as i32, &action);
                    }
                }
            });
            menu.append(&button);
        }
        popover.set_child(Some(&menu));

        popover.connect_closed(|popover| {
            popover.unparent();
        });
        popover.popup();
    }

    pub fn apply_file_preview(&self, generation: u64, result: Result<PreviewData, String>) {
        if !self.search_open.get() || self.preview_generation.get() != generation {
            return;
        }
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                self.search_preview_file_meta.set_label("PREVIEW ERROR");
                self.search_preview_error.set_label(&error);
                self.search_preview_stack.set_visible_child_name("error");
                return;
            }
        };
        self.search_preview_file_meta
            .set_label(&format_preview_metadata(&data.metadata));
        match data.content {
            PreviewContent::Text { text, highlights } => {
                let buffer = self.search_preview_text.buffer();
                buffer.set_text(&text);
                for span in highlights {
                    let Some(name) = HIGHLIGHT_NAMES.get(span.style) else {
                        continue;
                    };
                    let tag_name = format!("mithshell-highlight-{}", name.replace('.', "-"));
                    let table = buffer.tag_table();
                    let tag = table.lookup(&tag_name).unwrap_or_else(|| {
                        let tag = gtk::TextTag::new(Some(&tag_name));
                        tag.set_foreground(Some(highlight_color(name)));
                        table.add(&tag);
                        tag
                    });
                    let start = buffer.iter_at_offset(span.start);
                    let end = buffer.iter_at_offset(span.end);
                    buffer.apply_tag(&tag, &start, &end);
                }
                let scroller = self.search_preview_text_scroll.clone();
                glib::idle_add_local_once(move || {
                    scroller.hadjustment().set_value(0.0);
                    scroller.vadjustment().set_value(0.0);
                });
                self.search_preview_stack.set_visible_child_name("text");
            }
            PreviewContent::Image(image) | PreviewContent::VideoThumbnail(image) => {
                let texture = gtk::gdk::MemoryTexture::new(
                    image.width,
                    image.height,
                    if image.alpha {
                        gtk::gdk::MemoryFormat::R8g8b8a8
                    } else {
                        gtk::gdk::MemoryFormat::R8g8b8
                    },
                    &glib::Bytes::from_owned(image.pixels),
                    image.stride,
                );
                self.search_preview_picture.set_paintable(Some(&texture));
                self.search_preview_stack.set_visible_child_name("picture");
            }
            PreviewContent::Generic => {
                self.search_preview_stack.set_visible_child_name("icon");
            }
        }
    }

    pub fn open_search(self: &Rc<Self>) {
        if self.search_open.get() {
            if self.launcher_presentation == crate::config::LauncherPresentation::Independent {
                self.search_window.present();
            } else {
                self.window.present();
            }
            self.window.present();
            self.schedule_search_entry_focus();
            return;
        }

        let start = self.geometry.get();
        self.clear_osd();
        self.dashboard_open.set(false);
        self.weather_open.set(false);
        self.search_open.set(true);
        self.embed_current_notification_for_search();
        self.search_plugin_toggle.set_active(false);
        self.search_stack.set_visible_child_name("results");
        self.search_history.borrow_mut().reset_navigation();
        self.search_entry.set_text("");
        clear_list_box(&self.search_results);
        *self.search_snapshot.borrow_mut() = None;
        self.clear_search_preview();
        if self.search_connected.get() {
            self.search_status
                .set_label(if self.search_selection.get().is_some() {
                    "ACTION STILL PENDING"
                } else {
                    "READY  //  TYPE TO SEARCH"
                });
            (self.actions.tarragon_status)();
        }
        self.reconcile_view();
        if self.launcher_presentation == crate::config::LauncherPresentation::Independent {
            self.present_search_window(start);
        }
        self.schedule_search_entry_focus();
    }

    fn search_target_geometry(&self) -> Geometry {
        Geometry {
            width: f64::from(self.metrics.search_width),
            height: f64::from(self.metrics.search_height),
            y: f64::from(self.metrics.search_y),
        }
    }

    fn present_search_window(self: &Rc<Self>, start: Geometry) {
        let generation = self.search_animation_generation.get().wrapping_add(1);
        self.search_animation_generation.set(generation);
        let integrated =
            self.launcher_presentation == crate::config::LauncherPresentation::Integrated;
        let profile = self.motion_profile(crate::ui::motion::Transition::LauncherOpen);
        let animate = !profile.duration.is_zero();
        let target = self.search_target_geometry();
        if integrated {
            // The launcher owns the real island surface in this mode, so the
            // fixed-size layer canvas is retained and only its clipped child is
            // replaced; resizing the layer window would leave stale opaque
            // rectangles behind. `ensure_integrated_search_host` already mounted
            // search in the shared Fixed, and reparenting it again during
            // allocation triggers gtk_widget_insert_after criticals that can
            // invalidate a later callback.
            self.search_window.set_visible(false);
        }
        self.search.set_opacity(if animate { 0.0 } else { 1.0 });
        self.search.set_can_target(true);
        self.apply_search_geometry(if animate { start } else { target });
        self.refresh_keyboard_mode();
        // Map the outside-click catcher first, then raise the actual search
        // host above it. This ordering is required for IPC-opened launchers:
        // the catcher dismisses outside clicks without stealing search input.
        self.dismiss_window.present();
        if !integrated {
            self.search_window.present();
        }
        self.window.present();
        if !animate {
            return;
        }

        let start_time = Cell::new(None::<i64>);
        let weak = Rc::downgrade(self);
        self.search.add_tick_callback(move |_, frame_clock| {
            let Some(island) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if island.search_animation_generation.get() != generation || !island.search_open.get() {
                return glib::ControlFlow::Break;
            }
            let now = frame_clock.frame_time();
            let started = if let Some(started) = start_time.get() {
                started
            } else {
                start_time.set(Some(now));
                now
            };
            let elapsed = Duration::from_micros((now - started).max(0) as u64);
            let progress = profile.progress(elapsed);
            island.apply_search_geometry(start.interpolate(target, progress));
            island.search.set_opacity(progress);
            if progress >= 1.0 {
                if integrated {
                    island.apply_geometry(target);
                } else {
                    island.apply_search_geometry(target);
                }
                island.search.set_opacity(1.0);
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    pub(super) fn dismiss_search_window(self: &Rc<Self>, target: Geometry) {
        let integrated = self.launcher_presentation
            == crate::config::LauncherPresentation::Integrated
            && self
                .surface
                .child()
                .is_some_and(|child| child == self.search.clone().upcast::<gtk::Widget>());
        if !integrated && !self.search_window.is_visible() {
            return;
        }
        self.search.set_can_target(false);
        self.dismiss_window.present();
        if !integrated {
            self.search_window.present();
        }
        self.window.present();
        let generation = self.search_animation_generation.get().wrapping_add(1);
        self.search_animation_generation.set(generation);
        let profile = self.motion_profile(crate::ui::motion::Transition::LauncherClose);
        if profile.duration.is_zero() {
            self.hide_search_window();
            return;
        }

        let start = self.search_geometry.get();
        let start_opacity = self.search.opacity();
        let start_time = Cell::new(None::<i64>);
        let weak = Rc::downgrade(self);
        self.search.add_tick_callback(move |_, frame_clock| {
            let Some(island) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if island.search_animation_generation.get() != generation {
                return glib::ControlFlow::Break;
            }
            let now = frame_clock.frame_time();
            let started = if let Some(started) = start_time.get() {
                started
            } else {
                start_time.set(Some(now));
                now
            };
            let elapsed = Duration::from_micros((now - started).max(0) as u64);
            let progress = profile.progress(elapsed);
            if integrated {
                island.apply_geometry(start.interpolate(target, progress));
            } else {
                island.apply_search_geometry(start.interpolate(target, progress));
            }
            island
                .search
                .set_opacity(lerp(start_opacity, 0.0, progress));
            if progress >= 1.0 {
                island.hide_search_window();
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    pub(super) fn apply_search_geometry(&self, geometry: Geometry) {
        self.search_geometry.set(geometry);
        if self.launcher_presentation == crate::config::LauncherPresentation::Integrated {
            self.apply_geometry(geometry);
            return;
        }
        let width = geometry.width.round() as i32;
        let height = geometry.height.round() as i32;
        let x = (self.metrics.search_window_width - width) / 2;
        let y = geometry.y.round() as i32;
        self.search_surface.set_size_request(width, height);
        self.search_fixed
            .move_(&self.search_surface, f64::from(x), f64::from(y));
        self.search_surface
            .hadjustment()
            .set_value(f64::from((self.metrics.search_width - width) / 2));
        self.search_surface.vadjustment().set_value(0.0);
        if let Some(surface) = self.search_window.surface() {
            let region = gtk::cairo::Region::create_rectangle(&gtk::cairo::RectangleInt::new(
                x, y, width, height,
            ));
            surface.set_input_region(Some(&region));
        }
    }

    pub(super) fn hide_search_window(self: &Rc<Self>) {
        self.search_animation_generation
            .set(self.search_animation_generation.get().wrapping_add(1));
        if self.launcher_presentation == crate::config::LauncherPresentation::Integrated {
            // Move the widget back through the guarded ownership helper. Do
            // not mutate either parent directly while GTK is allocating.
            self.restore_integrated_search_host();
            self.search.set_can_target(false);
            let destination = if self.dashboard_open.get() {
                View::Dashboard
            } else if self.weather_open.get() {
                View::Weather
            } else {
                self.current_view.get()
            };
            self.current_view.set(destination);
            self.finish_view(destination);
        } else {
            self.search_window.set_visible(false);
            if self.search_window.is_realized() {
                gtk::prelude::WidgetExt::unrealize(&self.search_window);
            }
        }
        self.release_search_content();
        self.search.set_opacity(1.0);
        self.refresh_keyboard_mode();
    }

    pub(super) fn release_search_content(&self) {
        // A temporary OSD can cover the launcher without closing its session.
        if self.search_open.get() {
            return;
        }
        self.search_generation
            .set(self.search_generation.get().wrapping_add(1));
        self.search_snapshot.borrow_mut().take();
        clear_list_box(&self.search_results);
        clear_list_box(&self.search_plugins);
        if self.search_preview_key.borrow().is_some() {
            self.clear_search_preview();
        }
    }

    pub(super) fn finish_search_session(&self) {
        self.search_selection.set(None);
        if self.search_open.replace(false) {
            self.forget_search();
            for view in self.search_parents.take() {
                if let Some(id) = view.submission {
                    (self.actions.search)(SearchChange::Forget(id));
                }
            }
            self.search_back_button.set_sensitive(false);
            self.search_destination.take();
            self.set_search_heading("", Some(ROOT_PLACEHOLDER));
            self.record_search_query();
        }
    }

    fn record_search_query(&self) {
        self.search_history
            .borrow_mut()
            .record(self.search_entry.text().as_str());
    }

    pub(super) fn recall_search_query(&self, older: bool) {
        let query = self
            .search_history
            .borrow_mut()
            .recall(older, self.search_entry.text().as_str());
        if let Some(query) = query {
            // `changed` is synchronous; keep programmatic recall from ending
            // navigation, while dispatching the recalled query as usual.
            self.search_history_recalling.set(true);
            self.search_entry.set_text(&query);
            self.search_history_recalling.set(false);
            self.search_entry.grab_focus();
            self.search_entry.set_position(-1);
        }
    }

    pub(super) fn schedule_search(self: &Rc<Self>, text: String) {
        if self.restoring_search.get() {
            return;
        }
        self.search_selection.set(None);
        let generation = self.search_generation.get().wrapping_add(1);
        self.search_generation.set(generation);
        self.forget_search();
        if !self.search_open.get() {
            return;
        }
        if text.trim().is_empty() && self.search_destination.borrow().is_none() {
            self.clear_query_results();
            if self.search_connected.get() {
                self.search_status.set_label("READY  //  TYPE TO SEARCH");
            }
            return;
        }
        if self.search_connected.get() {
            self.search_status.set_label("SEARCHING");
        }

        let now = Instant::now();
        let throttle_elapsed = self
            .last_search_dispatch
            .get()
            .is_none_or(|last| now.duration_since(last) >= SEARCH_THROTTLE);
        if throttle_elapsed {
            self.dispatch_search(text);
            return;
        }

        // Inside the window: coalesce until it closes. The generation check
        // means only the final keystroke of the burst is actually sent.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(SEARCH_THROTTLE, move || {
            if let Some(island) = weak.upgrade()
                && island.search_open.get()
                && island.search_generation.get() == generation
            {
                island.dispatch_search(text);
            }
        });
    }

    fn dispatch_search(self: &Rc<Self>, text: String) {
        crate::latency::mark_dispatch();
        self.last_search_dispatch.set(Some(Instant::now()));
        let mut input = SearchInput::new(text);
        input.destination = self.search_destination.borrow().clone();
        self.search_dispatched.set(Some(input.id));
        (self.actions.search)(SearchChange::Submit(input));
    }

    fn forget_search(&self) {
        if let Some(id) = self.search_dispatched.take() {
            (self.actions.search)(SearchChange::Forget(id));
        }
    }

    fn set_search_heading(&self, title: &str, placeholder: Option<&str>) {
        self.search_title.set_label(title);
        self.search_title.set_visible(!title.is_empty());
        self.search_entry.set_placeholder_text(placeholder);
    }

    fn set_view_text(&self, text: &str) {
        self.restoring_search.set(true);
        self.search_entry.set_text(text);
        self.restoring_search.set(false);
        self.search_entry.grab_focus();
        self.search_entry.set_position(-1);
    }

    fn open_destination(
        self: &Rc<Self>,
        destination: Destination,
        title: Option<&str>,
        placeholder: Option<&str>,
    ) {
        if destination.plugin.is_empty()
            || destination
                .context
                .as_ref()
                .is_some_and(|c| c.len() > 4096 || c.contains('\0'))
        {
            self.search_status.set_label("Invalid TarraGon destination");
            return;
        }
        let snapshot = self.search_snapshot.take();
        let selected = self.search_results.selected_row().and_then(|row| {
            snapshot
                .as_ref()?
                .list
                .get(row.index() as usize)
                .map(|r| (r.plugin.clone(), r.id.clone()))
        });
        self.search_parents.borrow_mut().push(SavedView {
            destination: self.search_destination.replace(Some(destination.clone())),
            text: self.search_entry.text().to_string(),
            title: self.search_title.text().to_string(),
            placeholder: self.search_entry.placeholder_text(),
            submission: self.search_dispatched.take(),
            snapshot,
            selected,
            scroll: self.search_results.adjustment().map_or(0., |a| a.value()),
        });
        self.search_back_button.set_sensitive(true);
        self.search_selection.set(None);
        self.set_search_heading(title.unwrap_or(""), placeholder);
        self.clear_query_results();
        self.set_view_text(&destination.text);
        self.schedule_search(destination.text);
    }

    pub(super) fn search_back(self: &Rc<Self>) -> bool {
        let Some(view) = self.search_parents.borrow_mut().pop() else {
            return false;
        };
        self.search_back_button
            .set_sensitive(!self.search_parents.borrow().is_empty());
        self.forget_search();
        self.search_generation
            .set(self.search_generation.get().wrapping_add(1));
        self.search_selection.set(None);
        self.search_destination.replace(view.destination);
        self.set_search_heading(&view.title, view.placeholder.as_deref());
        self.set_view_text(&view.text);
        self.clear_query_results();
        self.search_dispatched.set(view.submission);
        self.search_status.set_label("READY");
        if let Some(snapshot) = view.snapshot {
            self.update_tarragon_results(&snapshot);
            if let Some((plugin, id)) = view.selected
                && let Some(index) = snapshot
                    .list
                    .iter()
                    .position(|r| r.plugin == plugin && r.id == id)
                && let Some(row) = self.search_results.row_at_index(index as i32)
            {
                self.search_results.select_row(Some(&row));
            }
            // The restored rows get their scroll range during the next layout.
            let generation = self.search_generation.get();
            let weak = Rc::downgrade(self);
            let laid_out = Cell::new(false);
            self.search_results.add_tick_callback(move |list, _| {
                if !laid_out.replace(true) {
                    return glib::ControlFlow::Continue;
                }
                if weak
                    .upgrade()
                    .is_some_and(|w| w.search_generation.get() == generation)
                    && let Some(adjustment) = list.adjustment()
                {
                    adjustment.set_value(view.scroll);
                }
                glib::ControlFlow::Break
            });
        }
        true
    }

    pub(super) fn move_search_selection(&self, offset: i32) {
        let count = self
            .search_snapshot
            .borrow()
            .as_ref()
            .map_or(0, |snapshot| snapshot.list.len() as i32);
        if count == 0 {
            return;
        }
        let current = self
            .search_results
            .selected_row()
            .map_or(0, |row| row.index());
        let target = (current + offset).clamp(0, count - 1);
        if let Some(row) = self.search_results.row_at_index(target) {
            self.search_results.select_row(Some(&row));
            row.grab_focus();
            self.search_entry.grab_focus();
        }
    }

    pub(super) fn activate_search_result(self: &Rc<Self>, index: i32) {
        let action = {
            let snapshot = self.search_snapshot.borrow();
            let Some(result) = snapshot.as_ref().and_then(|s| s.list.get(index as usize)) else {
                return;
            };
            let Some(action) = result.default_action() else {
                self.search_status.set_label(if result.actions.is_empty() {
                    "RESULT HAS NO ACTION"
                } else {
                    "SHIFT+ENTER FOR ACTIONS"
                });
                return;
            };
            action.clone()
        };
        self.execute_search_action(index, &action);
    }

    pub(super) fn execute_search_action(self: &Rc<Self>, index: i32, action: &TarragonAction) {
        if !self.search_open.get() || !self.search_connected.get() {
            return;
        }
        let (query_id, plugin, result_id) = {
            let snapshot = self.search_snapshot.borrow();
            let Some(snapshot) = snapshot.as_ref().filter(|s| {
                Some(s.submission) == self.search_dispatched.get()
                    && s.input == self.search_entry.text().as_str()
            }) else {
                return;
            };
            let Some(result) = snapshot.list.get(index as usize) else {
                return;
            };
            (
                snapshot.query_id.clone(),
                result.plugin.clone(),
                result.id.clone(),
            )
        };
        if action.action_type.as_deref() == Some("open") {
            if let Some(mut destination) = action.destination.clone() {
                destination.issuer = plugin;
                self.open_destination(
                    destination,
                    action.title.as_deref(),
                    action.placeholder.as_deref(),
                );
            }
            return;
        }
        if action.action_type.as_deref() == Some("query_replace") {
            if let Some(query) = action.query.as_deref() {
                self.record_search_query();
                self.search_destination.take();
                self.set_view_text(query);
                self.schedule_search(query.to_owned());
            } else {
                self.search_status.set_label("QUERY REPLACE HAS NO QUERY");
            }
            return;
        }
        let Some(owner) = PendingSelection::begin(
            &self.search_selection,
            self.search_connected.get(),
            action.action_type.as_deref() == Some("keep_open"),
        ) else {
            return;
        };
        self.record_search_query();
        self.search_status.set_label("RUNNING ACTION");
        (self.actions.select)(TarragonSelection {
            owner,
            query_id,
            context: self
                .search_destination
                .borrow()
                .as_ref()
                .filter(|d| d.plugin == plugin)
                .and_then(|d| d.context.clone()),
            plugin,
            result_id,
            action: action.name.clone(),
            offer_id: action.offer_id.clone(),
            no_frecency: action.no_frecency,
        });
    }
}

fn scrolled_window_contains(surface: &gtk::ScrolledWindow, content: &gtk::Fixed) -> bool {
    let content = content.clone().upcast::<gtk::Widget>();
    let mut child = surface.child();
    for _ in 0..3 {
        let Some(candidate) = child else {
            return false;
        };
        if candidate == content {
            return true;
        }
        child = candidate.first_child();
    }
    false
}

/// Production ownership transition used by integrated `View::Search`.
/// Reconciliation may call this repeatedly; parent identity is authoritative
/// and an already-mounted widget is only repositioned, never re-added.
fn mount_integrated_search(
    search_surface: &gtk::ScrolledWindow,
    content: &gtk::Fixed,
    search: &gtk::Box,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
) {
    let content_widget = content.clone().upcast::<gtk::Widget>();
    if search
        .parent()
        .is_some_and(|parent| parent == content_widget)
    {
        content.move_(search, f64::from(x), f64::from(y));
        search.set_size_request(width, height);
        return;
    }
    if search_surface.child().is_some() {
        search_surface.set_child(None::<&gtk::Widget>);
    }
    // ScrolledWindow may interpose an internal viewport parent. Ensure the
    // actual widget is detached before Fixed::put, even when that parent is
    // not the public ScrolledWindow object.
    if search.parent().is_some() {
        search.unparent();
    }
    content.put(search, f64::from(x), f64::from(y));
    search.set_size_request(width, height);
}

fn restore_independent_search(
    search_surface: &gtk::ScrolledWindow,
    content: &gtk::Fixed,
    search: &gtk::Box,
) {
    if search
        .parent()
        .is_some_and(|parent| parent == content.clone().upcast::<gtk::Widget>())
    {
        content.remove(search);
        search_surface.set_child(Some(search));
    }
}

/// Production focus guard used after an integrated host return. The parent and
/// root checks make a queued callback harmless after close, interruption, or a
/// reparent that has not yet completed.
fn focus_integrated_search_entry(
    entry: &gtk::SearchEntry,
    search: &gtk::Box,
    content: &gtk::Fixed,
    window: &gtk::Widget,
) -> bool {
    let content_widget = content.clone().upcast::<gtk::Widget>();
    if !window.is_visible()
        || search
            .parent()
            .is_none_or(|parent| parent != content_widget)
        || search.root().is_none_or(|root| root != *window)
    {
        return false;
    }
    entry.grab_focus()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_ownership_is_monitor_local_and_preserves_keep_open() {
        let first = Cell::new(None);
        let second = Cell::new(None);
        let owner = PendingSelection::begin(&first, true, true).unwrap();
        let other = PendingSelection::begin(&second, true, false).unwrap();
        assert_ne!(owner, other);
        assert_eq!(PendingSelection::complete(&second, owner), None);
        assert_eq!(PendingSelection::complete(&first, owner), Some(true));
        assert_eq!(PendingSelection::complete(&second, other), Some(false));
    }

    #[test]
    fn stale_session_completion_cannot_change_reopened_launcher() {
        let session = Cell::new(None);
        let old = PendingSelection::begin(&session, true, false).unwrap();
        session.set(None); // finish_search_session
        let new = PendingSelection::begin(&session, true, true).unwrap();
        assert_eq!(PendingSelection::complete(&session, old), None);
        assert_eq!(PendingSelection::complete(&session, new), Some(true));
    }

    #[test]
    fn offline_activation_never_becomes_pending_and_reconnect_recovers() {
        let session = Cell::new(None);
        assert_eq!(PendingSelection::begin(&session, false, false), None);
        assert!(session.get().is_none());
        let owner = PendingSelection::begin(&session, true, false).unwrap();
        assert_eq!(PendingSelection::begin(&session, true, true), None);
        session.set(None); // update_tarragon_connection(false)
        assert_eq!(PendingSelection::complete(&session, owner), None);
        assert!(PendingSelection::begin(&session, true, false).is_some());
    }

    #[test]
    fn search_history_restores_draft_and_stops_at_boundaries() {
        let mut history = SearchHistory::default();
        assert_eq!(history.recall(true, "draft"), None);
        assert_eq!(history.recall(false, "draft"), None);
        history.record("first");
        history.record("second");

        assert_eq!(history.recall(true, "draft"), Some("second".into()));
        assert_eq!(history.recall(true, "second"), Some("first".into()));
        assert_eq!(history.recall(true, "first"), None);
        assert_eq!(history.recall(false, "first"), Some("second".into()));
        assert_eq!(history.recall(false, "second"), Some("draft".into()));
        assert_eq!(history.recall(false, "draft"), None);

        assert_eq!(history.recall(true, ""), Some("second".into()));
        assert_eq!(history.recall(false, "second"), Some(String::new()));
    }

    #[test]
    fn search_history_editing_and_recording_start_fresh_navigation() {
        let mut history = SearchHistory::default();
        history.record("first");
        history.record("second");
        history.recall(true, "original draft");
        history.reset_navigation(); // the entry's user-edit signal
        assert_eq!(history.recall(false, "edited second"), None);
        assert_eq!(history.recall(true, "edited second"), Some("second".into()));
        assert_eq!(
            history.recall(false, "second"),
            Some("edited second".into())
        );

        history.recall(true, "draft");
        history.record("third"); // action launch or close while browsing
        assert_eq!(history.recall(true, "new draft"), Some("third".into()));
        assert_eq!(history.recall(false, "third"), Some("new draft".into()));
    }

    #[test]
    fn search_history_deduplicates_bounds_and_preserves_query_text() {
        let mut history = SearchHistory::default();
        history.record(" \t ");
        for index in 0..101 {
            history.record(&format!("query {index}"));
        }
        history.record("query 50");
        assert_eq!(history.entries.len(), 100);
        assert_eq!(history.entries.first().unwrap(), "query 1");
        assert_eq!(history.recall(true, ""), Some("query 50".into()));
        assert_eq!(history.recall(true, "query 50"), Some("query 100".into()));

        history.record("= résumé ");
        assert_eq!(history.entries.len(), 100);
        assert_eq!(history.recall(true, ""), Some("= résumé ".into()));
    }

    #[test]
    #[ignore = "requires an isolated GTK display; run scripts/run-ui-regressions-gtk.py"]
    fn integrated_search_host_is_idempotent_on_real_widgets() {
        gtk::init().expect("GTK display");
        let search_surface = gtk::ScrolledWindow::new();
        let content = gtk::Fixed::new();
        let search = gtk::Box::new(gtk::Orientation::Vertical, 0);
        search_surface.set_child(Some(&search));

        mount_integrated_search(&search_surface, &content, &search, 820, 620, 20, 40);
        assert!(
            search
                .parent()
                .is_some_and(|parent| parent == content.clone().upcast::<gtk::Widget>())
        );
        mount_integrated_search(&search_surface, &content, &search, 820, 620, 30, 50);
        assert!(
            search
                .parent()
                .is_some_and(|parent| parent == content.clone().upcast::<gtk::Widget>())
        );
        assert!(search_surface.child().is_none());

        restore_independent_search(&search_surface, &content, &search);
        assert!(search_surface.child().is_some());
    }

    #[test]
    #[ignore = "requires an isolated GTK display; run scripts/run-ui-regressions-gtk.py"]
    fn integrated_return_focus_guard_handles_reparent_and_stale_close() {
        gtk::init().expect("GTK display");
        let window = gtk::Window::new();
        let content = gtk::Fixed::new();
        let search = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let entry = gtk::SearchEntry::new();
        search.append(&entry);
        content.put(&search, 0.0, 0.0);
        window.set_child(Some(&content));
        window.present();

        let host = window.clone().upcast::<gtk::Widget>();
        assert!(focus_integrated_search_entry(
            &entry, &search, &content, &host
        ));

        let temporary = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.remove(&search);
        temporary.append(&search);
        temporary.remove(&search);
        content.put(&search, 0.0, 0.0);
        assert!(focus_integrated_search_entry(
            &entry, &search, &content, &host
        ));

        window.set_visible(false);
        assert!(!focus_integrated_search_entry(
            &entry, &search, &content, &host
        ));
    }
}
