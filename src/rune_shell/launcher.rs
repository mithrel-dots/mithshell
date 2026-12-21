//! One TarraGon session per launcher. Detaching changes only its host.

mod history;
mod input;
mod menu;
mod pane;
mod preview;
mod session;

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use async_channel::Sender;
use rune::{
    Align, Cx, El, FieldMenuRequest, GrowthSpec, Key, KeyEvent, Mods, OverlayPlacement,
    PointerEvent, PointerPress, ScreenEdge, ScrollSpec, TextEdit, Tx, WaylandLayer,
};

use super::{
    icons::Icon,
    island::{self, Island},
    kit::{self, Size, rect, size},
    layers::{self, Companion, Layered, Role},
    outputs::Output,
    styles::{self, rgb},
    ui::{self, Frame, Me, State, Surface, Task, View},
};
use crate::{
    config::{AppConfig, MotionConfig, ShellConfig},
    motion::{Profile, Transition},
    tarragon::{ActionPermit, TarragonCommand, TarragonEvent, TarragonSnapshot},
};
pub(super) use history::retain_outputs;
use pane::Reveal;
pub(super) use session::action_settled;
use session::{Change, Session};

const SEARCH: &str = "box.island-surface.search-content";

/// Unscaled width of the card, without and with its preview pane: the list keeps its width and
/// the preview adds to it.
pub(super) const BASE_WIDTH: f32 = 832.;
pub(super) const WIDE_WIDTH: f32 = 1172.;
const HEIGHT: f32 = 620.;
const LIST_WIDTH: f32 = BASE_WIDTH - 40.;
/// The list narrows to this while the preview is open, giving the pane over half the box.
const PREVIEW_LIST_WIDTH: f32 = 480.;

const LIST: &str = "search-results";

/// A launcher and what shows it. Dropping it takes it off the screen and ends its queries.
pub(super) struct Launcher {
    view: Rc<RefCell<SearchView>>,
    host: Host,
}

enum Host {
    Island(Me<Island>),
    Own(Surface<SearchView>),
}

impl Drop for Launcher {
    fn drop(&mut self) {
        self.unmount();
    }
}

impl Launcher {
    /// On its own surface, next to `island` if the output has one.
    pub fn open(
        output: &Output,
        monitor: &str,
        island: Option<&Surface<Island>>,
        commands: Sender<TarragonCommand>,
        config: &AppConfig,
    ) -> Self {
        let available = Size::from(output.size);
        let (rem, pill) = match island {
            Some(island) => {
                let island = island.read();
                let bounds = island.central_bounds();
                (island.rem(), size(bounds.width, bounds.height))
            }
            None => island::launcher_origin(config, monitor, available),
        };
        let extent = extent(rem, available);
        let top = (available.height * 0.2)
            .min((available.height - extent.height - rem * 3.5).max(0.))
            .round();
        let placement = OverlayPlacement::Edge {
            edge: ScreenEdge::Top,
            margin: top,
            align: Align::Center,
            inset: 0.,
        };
        let spec = layers::role_spec("mithshell-search", &output.id, placement, extent.into())
            .wayland_layer(WaylandLayer::Overlay);
        let mut host = layers::Host::default();
        host.request(Role::Modal);
        let pill = size(pill.width.min(extent.width), pill.height.min(extent.height));
        let place = Place::Layer(Box::new(Own {
            host,
            grow: Grow::open(&config.shell, !ui::reduce_motion()),
            pill,
            extent,
            _companion: island.map(|island| island.read().companion()),
        }));
        let view = SearchView::new(place, rem, output, commands, &config.shell);
        let surface = Surface::open(spec, view);
        Self {
            view: surface.view().clone(),
            host: Host::Own(surface),
        }
    }

    /// Inside the island.
    pub fn mount(
        island: &Surface<Island>,
        commands: Sender<TarragonCommand>,
        shell: &ShellConfig,
    ) -> Self {
        let host = island.me().clone();
        let mut view = {
            let island = island.read();
            let place = Place::Island(host.clone());
            SearchView::new(place, island.rem(), island.output(), commands, shell)
        };
        let view = Rc::new_cyclic(|this| {
            view.me = Some(Me::embedded(this.clone(), island.handle()));
            RefCell::new(view)
        });
        let me = view.borrow().me().clone();
        // The island's field still holds what an earlier launcher searched for.
        me.send_edit(|_, edit, _| *edit = TextEdit::default());
        island.update(|island| island.set_launcher(Some(view.clone())));
        Self {
            view,
            host: Host::Island(host),
        }
    }

    fn unmount(&self) {
        if let Host::Island(island) = &self.host {
            island.update(|island| island.remove_launcher(&self.view));
        }
    }

    /// Shown and accepting input; a closing launcher is alive but not open.
    pub fn is_open(&self) -> bool {
        let view = self.view.borrow();
        !view.closed && !view.closing()
    }

    /// On screen, possibly animating out, and `present` can revive it.
    pub fn is_alive(&self) -> bool {
        !self.view.borrow().closed
    }

    /// Focus an open launcher or revive a closing one. Returns whether there was one.
    pub fn present(&self) -> bool {
        let mut view = self.view.borrow_mut();
        if view.closed {
            return false;
        }
        view.reopen();
        view.focus = true;
        view.me().redraw();
        if let Host::Own(surface) = &self.host {
            surface.activate();
        }
        true
    }

    pub fn is_detached(&self) -> bool {
        self.view.borrow().detached()
    }

    pub fn handle_event(&self, event: &TarragonEvent) {
        let event = event.clone();
        self.view
            .borrow()
            .me()
            .send_edit(move |view, edit, tx| view.event(event, edit, tx));
    }

    /// Unmap at once; for shutdown, reload and output removal.
    pub fn close(&self) {
        self.view.borrow_mut().finish();
    }

    /// Animate out when enabled, then unmap.
    pub fn dismiss(&self) {
        let closed = {
            let mut view = self.view.borrow_mut();
            view.close();
            view.me().redraw();
            view.closed
        };
        // The caller goes on to choose the island's next page.
        if closed {
            self.unmount();
        }
    }

    /// Move to a regular window if the view asked for one.
    fn detach(&mut self, output: Option<&Output>) {
        let Some((edit, permit)) = self.view.borrow_mut().detaching.take() else {
            return;
        };
        if !permit.is_current() || !self.is_open() {
            return;
        }
        self.unmount();
        let extent = {
            let mut view = self.view.borrow_mut();
            // Leaves the modal role before the window asks for the keyboard.
            view.place = Place::Window;
            view.focus = true;
            let limit = output.map_or(size(f32::MAX, f32::MAX), |output| output.size.into());
            extent(view.rem, limit)
        };
        self.host = Host::Own(Surface::window(
            self.view.clone(),
            edit,
            "mithshell-launcher",
            "Mithshell Launcher",
            extent.into(),
        ));
        self.view.borrow_mut().rearm();
    }
}

fn extent(rem: f32, available: Size) -> Size {
    size(
        (rem * WIDE_WIDTH / 16.).min(available.width).round(),
        (rem * HEIGHT / 16.).min(available.height).round(),
    )
}

enum Place {
    Island(Me<Island>),
    Layer(Box<Own>),
    /// A regular window, after `detach`.
    Window,
}

/// The independent launcher's surface keeps its full size; the box grows inside it.
struct Own {
    host: layers::Host<SearchView>,
    grow: Grow,
    /// The size of the island's pill, where the box starts and ends.
    pill: Size,
    extent: Size,
    _companion: Option<Companion>,
}

/// The search card. An island or a launcher's own surface shows it.
pub(super) struct SearchView {
    /// Set before the first frame, and again by `detach`.
    me: Option<Me<Self>>,
    place: Place,
    /// Its host's root font size.
    rem: f32,
    session: Session,
    preview: preview::Preview,
    menu: Option<menu::ActionMenu>,
    /// The field's context menu, while it is open.
    entry_menu: Option<FieldMenuRequest>,
    /// Focus the field on the next frame.
    focus: bool,
    /// A key acted last: rows that move under a resting pointer aren't hovered.
    keyboard: bool,
    scheduled: Option<Task>,
    detaching: Option<(TextEdit, ActionPermit)>,
    reveal: Reveal,
    /// Preview pane fade; on the independent host it also drives the width.
    fade: Grow,
    collapse: Option<Task>,
    viewport: Cell<Size>,
    /// The session is over; the shell drops the launcher.
    closed: bool,
}

impl View for SearchView {
    fn attached(&mut self, me: &Me<Self>) {
        self.me = Some(me.clone());
        if let Place::Layer(own) = &mut self.place {
            own.host.attach(me);
        }
    }

    fn view(&self, me: &Me<Self>, edit: &TextEdit, cx: &mut Cx<State>) -> El {
        // The island still fades out what it showed.
        if self.closed && !matches!(self.place, Place::Island(_)) {
            return rune::el();
        }
        self.viewport.set(cx.window_size().into());
        let card = self.card(me, edit);
        let root = match &self.place {
            Place::Layer(own) => self.growing(own, card),
            _ => card.w_full().h_full(),
        };
        if crate::latency::enabled() && self.session.page.snapshot.is_some() {
            crate::latency::mark_build();
        }
        root
    }

    fn poll(&mut self, tx: &mut Tx) -> Frame {
        if self.closed {
            return Frame::Idle;
        }
        if std::mem::take(&mut self.focus) {
            tx.focus_when_shown(input::KEY, false);
        }
        let mut frame = Frame::Idle;
        if let Place::Layer(own) = &mut self.place {
            frame = own.grow.poll();
            if own.grow.closing && !own.grow.animating() {
                self.finish();
                return Frame::Changed;
            }
        }
        if self.sync_preview(tx) {
            frame = frame.max(Frame::Changed);
        }
        self.sync_pane();
        frame.max(self.fade.poll())
    }

    /// Keys that arrive while nothing has focus. `key_down` sees the others before the field.
    fn key_edit(&mut self, event: &KeyEvent, edit: &mut TextEdit, tx: &mut Tx) -> bool {
        self.key_down(event, edit, tx)
    }

    fn field_menu(&mut self, request: FieldMenuRequest, tx: &mut Tx) {
        if super::actions_blocked() || self.closing() {
            return tx.resolve_field_menu(None);
        }
        self.menu = None;
        self.entry_menu = Some(request);
    }

    fn closed(&mut self) {
        self.finish();
    }
}

impl Layered for SearchView {
    fn dismiss(&mut self, escape: bool, tx: &mut Tx) {
        if !escape || !self.before_escape(tx) {
            self.close();
        }
    }
}

impl SearchView {
    fn new(
        place: Place,
        rem: f32,
        output: &Output,
        commands: Sender<TarragonCommand>,
        shell: &ShellConfig,
    ) -> Self {
        let history = history::History::for_output(&output.id);
        Self {
            me: None,
            place,
            rem,
            session: Session::new(commands, history).with_action_gate(super::ACTIONS.clone()),
            preview: preview::Preview::default(),
            menu: None,
            entry_menu: None,
            focus: true,
            keyboard: false,
            scheduled: None,
            detaching: None,
            reveal: Reveal::default(),
            fade: Grow::new(shell),
            collapse: None,
            viewport: Cell::default(),
            closed: false,
        }
    }

    fn me(&self) -> &Me<Self> {
        self.me.as_ref().expect("the launcher is attached")
    }

    fn detached(&self) -> bool {
        matches!(self.place, Place::Window)
    }

    fn closing(&self) -> bool {
        matches!(&self.place, Place::Layer(own) if own.grow.closing)
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// The island put the card on screen: focus the entry on the next frame.
    pub fn shown(&mut self) {
        self.focus = true;
    }

    pub fn set_rem(&mut self, rem: f32) {
        self.rem = rem;
    }

    /// Undo one step inside the launcher, such as a menu, before Escape closes it.
    pub fn before_escape(&mut self, tx: &mut Tx) -> bool {
        if self.entry_menu.take().is_some() {
            tx.resolve_field_menu(None);
        } else if self.menu.take().is_none() {
            if !self.session.has_parent() {
                return false;
            }
            self.me().send_edit(Self::back);
        }
        true
    }

    /// Timers belong to the surface that ran them: start them again on the new one.
    fn rearm(&mut self) {
        self.collapse = None;
        self.preview.forget();
        if self.scheduled.take().is_some() {
            self.schedule_query();
        }
    }

    /// Reverse an unfinished close from the painted frame; nothing is remapped.
    fn reopen(&mut self) {
        if let Place::Layer(own) = &mut self.place
            && own.grow.closing
        {
            own.grow
                .retarget(1., Transition::LauncherOpen, !ui::reduce_motion());
            own.host.request(Role::Modal);
        }
    }

    fn close(&mut self) {
        if let Place::Layer(own) = &mut self.place {
            if own.grow.closing {
                return;
            }
            own.grow
                .retarget(0., Transition::LauncherClose, !ui::reduce_motion());
            if own.grow.animating() {
                // The surface stays mapped until the animation ends but must not take input.
                own.host.request(Role::Raised);
                self.menu = None;
                return;
            }
        }
        self.finish();
    }

    fn finish(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.scheduled = None;
        self.session.finish();
        ui::defer(|shell, _| shell.sync_notices());
    }

    fn event(&mut self, event: TarragonEvent, edit: &mut TextEdit, tx: &mut Tx) {
        if self.closed {
            return;
        }
        // Actions in flight are process-wide: another launcher's changes this status line too.
        let settled = matches!(
            event,
            TarragonEvent::Selection { .. } | TarragonEvent::Connection { .. }
        );
        let selected = self.session.page.selected;
        let change = self.session.event(event, edit);
        if change == Change::None && !settled {
            return tx.live_only();
        }
        if change == Change::Redraw && selected != self.session.page.selected {
            self.reveal_selected(tx);
        }
        self.apply(change, tx);
        if crate::latency::enabled() {
            tx.after_presented(|_: &mut State, _, _| crate::latency::mark_paint());
        }
    }

    fn apply(&mut self, change: Change, tx: &mut Tx) {
        match change {
            Change::None | Change::Redraw => {}
            Change::Close => self.close(),
            Change::Text => {
                self.focus = true;
                self.reveal_selected(tx);
            }
            Change::Query => {
                self.focus = true;
                self.schedule_query();
            }
        }
        self.retire_menu();
    }

    fn retire_menu(&mut self) {
        self.menu.take_if(|menu| !menu.valid(&self.session.page));
    }

    fn reveal_selected(&self, tx: &mut Tx) {
        let page = &self.session.page;
        if let Some(snapshot) = &page.snapshot
            && page.selected < snapshot.list.len()
        {
            tx.instant();
            tx.scroll_into_view_in(self.list_key(), row_key(snapshot, page.selected));
        }
    }

    /// Each page keeps its own scroll position.
    fn list_key(&self) -> String {
        format!("{LIST}-{}", self.session.depth())
    }

    fn detach(&mut self, edit: &mut TextEdit, _: &mut Tx) {
        if self.detached() {
            return;
        }
        if let Some(permit) = super::action_permit() {
            self.detaching = Some((edit.clone(), permit));
            ui::defer(|shell, _| {
                for (name, launcher) in &mut shell.launchers {
                    launcher.detach(shell.displays.get(name));
                }
                shell.sync_notices();
            });
        }
    }

    fn back(&mut self, edit: &mut TextEdit, tx: &mut Tx) {
        let change = self.session.back(edit);
        self.apply(change, tx);
    }

    fn reload(&mut self, _: &mut TextEdit, tx: &mut Tx) {
        let change = self.session.reload();
        self.apply(change, tx);
    }

    fn activate(&mut self, edit: &mut TextEdit, tx: &mut Tx) {
        let change = self.session.activate(edit);
        self.apply(change, tx);
    }

    fn select(&mut self, step: isize, tx: &mut Tx) {
        let page = &mut self.session.page;
        if let Some(snapshot) = &page.snapshot {
            page.selected = page
                .selected
                .saturating_add_signed(step)
                .min(snapshot.list.len().saturating_sub(1));
            self.reveal_selected(tx);
            self.focus = true;
        }
    }

    /// The launcher's own keys, before the field or a button gets them.
    fn key_down(&mut self, event: &KeyEvent, edit: &mut TextEdit, tx: &mut Tx) -> bool {
        if super::actions_blocked() || self.closed || self.closing() {
            return true;
        }
        self.keyboard = true;
        let held = event.mods;
        let plain = held == Mods::NONE;
        let ctrl = |shift| held.cmd && held.shift == shift && !held.alt && !held.logo;
        let alt = held == Mods::ALT;
        let shift = held == Mods::SHIFT;
        if event.key == Key::Escape {
            let menu = self.entry_menu.is_some() || self.menu.is_some();
            if (menu || plain && self.detached()) && !self.before_escape(tx) {
                self.close();
            } else if plain && !menu && !self.detached() {
                layers::dismiss(true);
            }
            // The field would give up its focus.
            return true;
        }
        if self.entry_menu.take().is_some() {
            tx.resolve_field_menu(None);
        }
        if self.menu.is_some() {
            match &event.key {
                Key::Up => self.menu_step(false, tx),
                Key::Down => self.menu_step(true, tx),
                Key::Tab => self.menu_step(!held.shift, tx),
                Key::Enter if !tx.key_repeat() => self.choose_action(None, edit, tx),
                Key::Text(text) if text == " " => self.choose_action(None, edit, tx),
                _ => {}
            }
            return true;
        }
        let entry = tx.text_focused();
        // Only a press on the preview's text takes focus without giving it to a control.
        let preview = tx.focused().is_none();
        if preview && self.session.connected() && belongs_to_query(event) {
            let before = edit.text.clone();
            edit.key(event, None);
            if edit.text != before {
                self.text_changed(edit, tx);
            }
            self.focus = true;
            return true;
        }
        match &event.key {
            Key::Up if plain => self.select(-1, tx),
            Key::Down if plain => self.select(1, tx),
            Key::Up | Key::Down if alt && self.session.connected() => {
                let older = event.key == Key::Up;
                if let Some(query) = self.session.history.recall(older, &edit.text) {
                    edit.replace_text_recorded(query);
                    self.session.page.text.clone_from(&edit.text);
                    self.schedule_query();
                    self.focus = true;
                }
            }
            Key::Left if alt => self.back(edit, tx),
            // Rune would scroll the list away from the selection.
            Key::PageUp | Key::PageDown if entry => {}
            Key::Function(5) if plain => self.reload(edit, tx),
            Key::Command('r') if ctrl(false) => self.reload(edit, tx),
            Key::Enter if plain && (entry || preview) => {
                if !tx.key_repeat() {
                    self.activate(edit, tx);
                }
            }
            Key::Enter | Key::Function(10) if shift => self.open_actions(tx),
            Key::ContextMenu if plain => self.open_actions(tx),
            Key::Command('o') if ctrl(true) => self.detach(edit, tx),
            // Ctrl+C copies the text preview's selection unless the query field has its own.
            Key::Command('c') if ctrl(false) && (!entry || !edit.has_any_selection()) => {
                let selected = tx.text_selection().map(|selection| selection.text.clone());
                match selected.filter(|text| !text.is_empty()) {
                    Some(text) => tx.copy(text),
                    None => return false,
                }
            }
            Key::Command('a') if ctrl(false) && preview => tx.select_all_text(preview::TEXT),
            _ => return false,
        }
        true
    }

    /// Clip the full-size launcher to a box growing from the island pill, as GTK did.
    fn growing(&self, own: &Own, card: El) -> El {
        let level = own.grow.level;
        let wide = BASE_WIDTH + (WIDE_WIDTH - BASE_WIDTH) * self.fade.level;
        let full = size(
            (self.rem * wide / 16.).min(own.extent.width),
            own.extent.height,
        );
        let shown = size(
            own.pill.width + (full.width - own.pill.width) * level,
            own.pill.height + (full.height - own.pill.height) * level,
        );
        let left = (own.extent.width - shown.width) / 2.;
        // Wayland has integer input rectangles.
        let region = rect(left.trunc(), 0., shown.width.trunc(), shown.height.trunc());
        let region = (!own.grow.closing).then_some(region);
        rune::el()
            .w_full()
            .h_full()
            .children(kit::input(region.as_slice()))
            .child(
                rect(left, 0., shown.width, shown.height)
                    .place(rune::el())
                    .key("box")
                    .clip_rounded(self.rem * 1.375)
                    .opacity(level)
                    .child(
                        card.absolute((shown.width - full.width) / 2., 0.)
                            .size(full.width, full.height),
                    ),
            )
    }

    fn card(&self, me: &Me<Self>, edit: &TextEdit) -> El {
        let u = self.rem / 16.;
        let level = self.fade.level;
        let list = LIST_WIDTH - (LIST_WIDTH - PREVIEW_LIST_WIDTH) * level;
        let results = rune::row()
            .w_full()
            .grow(1.)
            .min_h(0.)
            .gap(12. * u)
            // The list narrows as the pane fades in so the preview gets the larger share.
            .child(self.results(me).w(list * u).h_full())
            .children((self.reveal.open() || level > 0.).then(|| {
                // Fill to the header's right edge whatever the rounding or window size.
                rune::el()
                    .grow(1.)
                    .min_w(0.)
                    .h_full()
                    .opacity(level)
                    .child(self.preview_panel())
            }));
        let card = rune::col()
            .key("tarragon-launcher")
            .role("dialog")
            .label("TarraGon launcher")
            .padding(20. * u)
            .gap(10. * u)
            .radius(22. * u)
            .border(1., styles::Rgba::TRANSPARENT.into())
            .on_key_preview(me.on_key_edit(Self::key_down))
            // The controls and the preview's text take the focus themselves.
            .preserve_focus_on_press(true)
            // Nothing below would keep the focus.
            .on_background_press(|_: &mut State, _: &mut Tx| {})
            .on_pointer_move_local(me.on_with(|view, _: PointerEvent, tx| {
                if !std::mem::take(&mut view.keyboard) {
                    tx.live_only();
                }
            }));
        let card = styles::apply(SEARCH, card);
        let radius = card.vis.radii()[0];
        card
            // The box around it has rounded corners too: no outer shadow may show in them.
            .clip_rounded(radius)
            .child(self.header(me, edit))
            .child(self.status())
            .child(results)
            .children(self.action_menu(me))
            .children(self.entry_menu(me, edit))
    }

    fn header(&self, me: &Me<Self>, edit: &TextEdit) -> El {
        let u = self.rem / 16.;
        type Action = fn(&mut SearchView, &mut TextEdit, &mut Tx);
        let button = |label: &'static str, keys, icon, action: Option<Action>| {
            let class = match icon {
                Icon::Refresh => "button.close-button.search-reload-button",
                _ => "button.close-button",
            };
            let path = format!("{SEARCH} {class}");
            let tint = styles::foreground(&path, rgb(0xcac4d0));
            let button = rune::el()
                .key(label)
                .role("button")
                .label(label)
                .shortcut_hint(keys)
                .size(28. * u, 28. * u)
                .center()
                .radius(6. * u)
                .child(styles::chrome(icon, &path, "", 16., tint).el());
            match action {
                Some(action) => styles::hover(&path, button)
                    .focusable(true)
                    .press_on_return()
                    .focus_ring(1., 0., tint.into())
                    .cursor(rune::Cursor::Pointer)
                    .on_press(me.on_edit(move |view, edit, tx| {
                        if !super::actions_blocked() && !view.closing() {
                            action(view, edit, tx);
                        }
                    })),
                None => styles::apply(&path, button).opacity(0.5).disabled(true),
            }
        };
        let title = self.session.page.title.as_ref().filter(|s| !s.is_empty());
        rune::row()
            .w_full()
            .items_center()
            .gap(9. * u)
            .child(
                button(
                    "Back to previous view",
                    "Alt+Left",
                    Icon::Back,
                    self.session.has_parent().then_some(Self::back as Action),
                )
                .help("Back to previous view"),
            )
            .children(title.map(|title| {
                rune::text(title.clone())
                    .font(styles::font(SEARCH, self.rem))
                    .color(styles::foreground(SEARCH, rgb(0xe6e0e9)).into())
                    .max_w_frac(0.33)
                    .truncate()
            }))
            .child(self.entry(me, edit))
            .child(
                button(
                    "Reload TarraGon configuration and plugins",
                    "F5",
                    Icon::Refresh,
                    Some(Self::reload),
                )
                .help("Reload TarraGon configuration and plugins"),
            )
            .children((!self.detached()).then(|| {
                button(
                    "Open as regular window",
                    "Ctrl+Shift+O",
                    Icon::Expand,
                    Some(Self::detach),
                )
                .help("Open as regular window (Ctrl+Shift+O)")
            }))
    }

    fn status(&self) -> El {
        let u = self.rem / 16.;
        let path = format!("{SEARCH} label.search-status");
        let status = self.session.status();
        rune::row()
            .w_full()
            .h(19. * u)
            .items_center()
            .justify_between()
            .gap(8. * u)
            .child(
                styles::text(&path, status.clone(), 11. * u)
                    .key("status")
                    .role("status")
                    .label(status)
                    .truncate(),
            )
            .child(
                styles::text(&path, "Alt+↑↓ History", 11. * u)
                    .key("history-hint")
                    .help("Alt+↑: older query · Alt+↓: newer query or your draft"),
            )
    }

    fn results(&self, me: &Me<Self>) -> El {
        let list = rune::col()
            .key(self.list_key())
            .role("listbox")
            .label("Search results")
            .scroll(ScrollSpec::default())
            // A refresh keeps the scroll position, whatever happens to the rows above.
            .no_scroll_anchor();
        let list = styles::apply(&format!("{SEARCH} list.search-results"), list);
        let Some(snapshot) = self.session.page.snapshot.clone() else {
            return list;
        };
        let (me, rem, selected) = (me.clone(), self.rem, self.session.page.selected);
        let hover = !self.keyboard;
        let keys = snapshot.clone();
        list.child(
            rune::col()
                .key("rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    snapshot.list.len(),
                    rem * 55. / 16.,
                    move |_: &State, index| Cow::Owned(row_key(&keys, index)),
                    move |_: &State, index| {
                        result_row(&me, &snapshot, index, selected == index, hover, rem)
                    },
                ),
        )
    }

    /// The painted rows' snapshot is still the current one: a broadcast can replace or reorder
    /// them before a press ends.
    fn shows(&self, snapshot: &Rc<TarragonSnapshot>) -> bool {
        !super::actions_blocked()
            && !self.closing()
            && self
                .session
                .page
                .snapshot
                .as_ref()
                .is_some_and(|current| Rc::ptr_eq(current, snapshot))
    }
}

fn row_key(snapshot: &TarragonSnapshot, index: usize) -> String {
    let row = &snapshot.list[index];
    format!("result-{}\u{1f}{}", row.plugin, row.id)
}

fn result_row(
    me: &Me<SearchView>,
    snapshot: &Rc<TarragonSnapshot>,
    index: usize,
    selected: bool,
    hover: bool,
    rem: f32,
) -> El {
    let row = &snapshot.list[index];
    let u = rem / 16.;
    let label = if row.label.is_empty() {
        &row.id
    } else {
        &row.label
    };
    let source = if row.category.is_empty() {
        &row.plugin
    } else {
        &row.category
    };
    let state = if selected { ":selected" } else { "" };
    let path = format!("{SEARCH} list.search-results row.search-result{state}");
    let text = |class: &str, content: &str, size: f32| {
        styles::text(&format!("{path} label.{class}"), content.to_owned(), size).truncate()
    };
    let (pressed, chosen) = (snapshot.clone(), snapshot.clone());
    let element = rune::row()
        .role("option")
        .label(label.clone())
        .a11y_selected(selected)
        .position_in_set(index + 1, snapshot.list.len())
        .shortcut_hint("Enter")
        .w_full()
        .h(55. * u)
        .px(12. * u)
        .gap(12. * u)
        .items_center()
        .radius(13. * u)
        .focusable(false)
        .cursor(rune::Cursor::Pointer)
        .on_press(me.on_edit(move |view, edit, tx| {
            if view.shows(&pressed) {
                view.focus = true;
                view.session.page.selected = index;
                view.activate(edit, tx);
            }
        }))
        .on_secondary_press(me.on_with(move |view, _: PointerPress, tx| {
            if view.shows(&chosen) {
                view.session.page.selected = index;
                view.open_actions(tx);
            }
        }));
    let element = if hover {
        styles::hover(&path, element)
    } else {
        styles::apply(&path, element)
    };
    element
        .child(
            styles::foreign(
                Some(&row.icon),
                Icon::Search,
                &format!("{path} image.search-result-icon"),
                22.,
                styles::foreground(&path, rgb(0xcac4d0)),
            )
            .el(),
        )
        .child(
            rune::col()
                .grow(1.)
                .min_w(0.)
                .child(text("search-result-title", label, 14. * u))
                .children(
                    (!row.description.is_empty())
                        .then(|| text("search-result-description", &row.description, 11. * u)),
                ),
        )
        .child(text("search-result-plugin", source, 11. * u).max_w_frac(0.33))
}

/// Open and close of the independent launcher, and the preview pane's fade. The independent
/// launcher's box is the island pill at `level` 0 and its full size at 1, as opaque as `level`.
struct Grow {
    motion: Option<MotionConfig>,
    animation_ms: u32,
    level: f32,
    anim: Option<Tween>,
    closing: bool,
}

struct Tween {
    from: f32,
    to: f32,
    /// The first frame starts the clock, so a slow first frame shows the whole animation.
    start: Option<Instant>,
    profile: Profile,
}

impl Tween {
    fn at(&self, elapsed: Duration) -> f32 {
        self.from + (self.to - self.from) * self.profile.progress(elapsed) as f32
    }
}

impl Grow {
    fn new(shell: &ShellConfig) -> Self {
        Self {
            motion: shell.motion,
            animation_ms: shell.animation_ms,
            level: 0.,
            anim: None,
            closing: false,
        }
    }

    fn open(shell: &ShellConfig, enabled: bool) -> Self {
        let mut grow = Self::new(shell);
        grow.retarget(1., Transition::LauncherOpen, enabled);
        grow
    }

    /// Start from the painted level so a reversal never jumps.
    fn retarget(&mut self, to: f32, transition: Transition, enabled: bool) {
        self.closing = to == 0.;
        let profile = transition.resolve(self.motion, enabled, self.animation_ms);
        if profile.is_complete(Duration::ZERO) {
            self.level = to;
            self.anim = None;
        } else {
            self.anim = Some(Tween {
                from: self.level,
                to,
                start: None,
                profile,
            });
        }
    }

    fn animating(&self) -> bool {
        self.anim.is_some()
    }

    /// Advance to `now`; true while more frames are needed.
    fn step(&mut self, now: Instant) -> bool {
        if let Some(tween) = &mut self.anim {
            let elapsed = now.saturating_duration_since(*tween.start.get_or_insert(now));
            self.level = tween.at(elapsed);
            if tween.profile.is_complete(elapsed) {
                self.anim = None;
            }
        }
        self.animating()
    }

    fn poll(&mut self) -> Frame {
        if !self.animating() {
            Frame::Idle
        } else if self.step(Instant::now()) {
            Frame::Moving
        } else {
            Frame::Changed
        }
    }
}

/// A key typed while the preview's text is active that edits the query instead.
fn belongs_to_query(event: &KeyEvent) -> bool {
    let held = event.mods;
    if held.cmd || held.alt || held.logo {
        return false;
    }
    match &event.key {
        Key::Backspace | Key::Delete => true,
        Key::Text(text) => !text.is_empty() && !text.contains(char::is_control),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
