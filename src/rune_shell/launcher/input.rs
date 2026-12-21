//! The search field: Rune's own text input with the launcher's look, menu and query dispatch.

use rune::{Align, El, Side, TextEdit, Tx};

use super::{Icon, SearchView, menu, styles};
use crate::rune_shell::{
    action_permit,
    styles::rgb,
    ui::{Me, State},
};

pub(super) const KEY: &str = "query";
const ENTRY: &str = "box.island-surface.search-content entry.tarragon-search";

impl SearchView {
    pub(super) fn text_changed(&mut self, edit: &TextEdit, _: &mut Tx) {
        crate::latency::mark_keystroke();
        self.session.history.reset();
        self.session.page.text.clone_from(&edit.text);
        self.schedule_query();
        self.retire_menu();
    }

    pub(super) fn schedule_query(&mut self) {
        self.scheduled = None;
        self.session.invalidate();
        let Some(permit) = action_permit().filter(|_| self.session.needs_query()) else {
            return;
        };
        let delay = self.session.dispatch_delay();
        if delay.is_zero() {
            return self.session.dispatch(permit);
        }
        let generation = self.session.generation;
        let dispatch = self.me().after(delay, move |view, _| {
            view.scheduled = None;
            if permit.is_current() && !view.closed && view.session.generation == generation {
                view.session.dispatch(permit);
            }
        });
        self.scheduled = Some(dispatch);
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

    /// X11 and Wayland convention: a middle click pastes the primary selection where it lands.
    fn paste_primary(&mut self, tx: &mut Tx) {
        let Some(at) = tx.press_point().filter(|_| self.session.connected()) else {
            return;
        };
        self.focus = true;
        let me = self.me().clone();
        tx.text_offset_at(KEY, at.x, at.y, move |state: &mut State, offset, tx| {
            if let Some(offset) = offset {
                state.edit.set_caret(offset);
            }
            tx.read_primary_selection(move |_: &mut State, text, _| {
                if let Some(text) = text {
                    me.send_edit(move |view, edit, tx| {
                        edit.insert(&text.replace(['\r', '\n', '\t'], " "));
                        view.text_changed(edit, tx);
                    });
                }
            });
        });
    }

    pub(super) fn entry(&self, me: &Me<Self>, edit: &TextEdit) -> El {
        let u = self.rem / 16.;
        let connected = self.session.connected();
        let color = styles::foreground(ENTRY, rgb(0xe6e0e9));
        let tint = styles::foreground(ENTRY, rgb(0xcac4d0));
        let font = styles::font(ENTRY, self.rem);
        let height = 48. * u;
        let field = rune::text_input(edit, font)
            .key(KEY)
            // The whole height of the entry takes the pointer, not only its line.
            .py(((height - 2. - font.line_height) / 2.).max(0.))
            .role("searchbox")
            .label("TarraGon search")
            .single_line()
            .grow(1.)
            .min_w(0.)
            .color(color.into())
            .placeholder(
                self.placeholder().to_owned(),
                styles::color(&format!("{ENTRY} placeholder"))
                    .unwrap_or(color.alpha(0.65))
                    .into(),
            )
            .caret(
                color.into(),
                styles::background(&format!("{ENTRY} selection"), color.alpha(0.25)).into(),
            )
            .caret_blink(false)
            .read_only(!connected)
            .on_edit(|state: &mut State| &mut state.edit)
            .on_input_change(me.on_edit(|view, edit, tx| view.text_changed(edit, tx)))
            .on_middle_press(me.on(Self::paste_primary));
        let frame = rune::row()
            .grow(1.)
            .min_w(0.)
            .items_center()
            // GtkSearchEntry puts about 8px between its icon and text.
            .gap(8. * u)
            .h(height)
            .px(14. * u)
            .radius(19. * u)
            .border(1., styles::Rgba::TRANSPARENT.into())
            .on_background_press(me.on(|view, _| view.focus = true))
            .opacity(if connected { 1. } else { 0.55 });
        let state = if edit.focused && connected && !self.closing() {
            ":focus"
        } else {
            ""
        };
        styles::apply(&format!("{ENTRY}{state}"), frame)
            .child(styles::chrome(Icon::Search, ENTRY, "", 16., tint).el())
            .child(field)
            .children((connected && !edit.text.is_empty()).then(|| {
                rune::el()
                    .key("clear-query")
                    .role("button")
                    .label("Clear search")
                    .cursor(rune::Cursor::Pointer)
                    .focusable(true)
                    .press_on_return()
                    .focus_ring(1., 0., tint.into())
                    .on_press(me.on_edit(|view, edit, tx| {
                        edit.replace_text_recorded("");
                        view.text_changed(edit, tx);
                        view.focus = true;
                    }))
                    .child(
                        styles::foreign(
                            Some("edit-clear-symbolic"),
                            Icon::Close,
                            &format!("{ENTRY} image"),
                            16.,
                            tint,
                        )
                        .el(),
                    )
            }))
    }

    /// GtkText's context menu, in the launcher's action-menu style.
    pub(super) fn entry_menu(&self, me: &Me<Self>, edit: &TextEdit) -> Option<El> {
        let request = self.entry_menu.as_ref()?;
        let u = self.rem / 16.;
        let can = |id: &str| {
            let item = request.menu().find(id);
            item.is_some_and(|item| item.is_enabled())
        };
        let undo = self.session.connected() && edit.history_len().0 > 0;
        let items = [
            ("cut", "Cut", can("cut")),
            ("copy", "Copy", can("copy")),
            ("paste", "Paste", can("paste")),
            (
                "select-all",
                "Select all",
                !self.session.page.text.is_empty(),
            ),
            ("undo", "Undo", undo),
        ];
        let at = request.point();
        let menu = menu::surface(u)
            .key("entry-menu")
            .label("Search field")
            .w(160. * u)
            .anchored_rect([at.x, at.y, 0., 0.], Side::Bottom, Align::Start, 0.)
            .anchored_margin(8. * u)
            .children(items.into_iter().map(|(id, label, enabled)| {
                let item = menu::item(label, false, u);
                if !enabled {
                    return item.opacity(0.5).disabled(true);
                }
                item.on_press(me.on_edit(move |view, edit, tx| {
                    view.entry_menu = None;
                    view.focus = true;
                    if id != "undo" {
                        return tx.resolve_field_menu(Some(id));
                    }
                    tx.resolve_field_menu(None);
                    edit.undo();
                    if edit.text != view.session.page.text {
                        view.text_changed(edit, tx);
                    }
                }))
            }));
        let me = me.clone();
        Some(menu::layer(menu, move |state, tx| {
            me.on(|view, tx| {
                view.entry_menu = None;
                tx.resolve_field_menu(None);
            })(state, tx);
        }))
    }
}
