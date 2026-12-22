//! One top-anchored layer surface per output. Pages share a backing extent
//! while their paint and input region animate in surface-local coordinates.

mod calendar;
mod column;
mod content;
mod controls;
mod geometry;
mod host;
mod panel;
mod presentation;
mod transition;
mod visuals;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rune::{Align, El, ExclusiveZone, Live, OverlayPlacement, ScreenEdge, WaylandLayer};
use serde_json::json;

use super::{
    ShellState,
    circles::Circles,
    icons::Icon,
    kit::{self, Colors, Rect, Size, rect, size},
    launcher::SearchView,
    layers::{self, FullscreenOsd, Host},
    notices,
    outputs::Output,
    styles,
    tray_ui::TrayUi,
    ui::{self, Me, Surface, Task},
};
use crate::{
    config::AppConfig,
    hyprland,
    ipc::{IpcCommand, MonitorTarget, OsdKind},
    motion,
    state::OsdState,
};
pub(super) use content::clip_lines;
use content::{Chip, Content, Header};
use geometry::{Frame, Layout};
pub(super) use presentation::OsdFace;
use transition::{Animation, Sample, Stage};
pub(super) use visuals::weather_icon;

#[derive(Clone, Debug)]
pub(super) enum Page {
    Compact,
    Dashboard,
    Weather,
    Osd {
        state: OsdState,
        launcher_open: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Weather,
}

pub(super) struct Island {
    /// Set before the first frame.
    me: Option<Me<Self>>,
    column: Option<column::Column>,
    host: Host<Self>,
    fullscreen_osd: FullscreenOsd,
    circles: Option<Circles>,
    output: Output,
    monitor: String,
    tray_ui: Rc<RefCell<TrayUi>>,
    layout: Layout,
    config: AppConfig,
    launcher: Option<Rc<RefCell<SearchView>>>,
    launcher_wide: bool,
    selected_service: Option<String>,
    tab: Option<Tab>,
    osd: Option<(OsdState, Task)>,
    content: Content,
    colors: Colors,
    size: Size,
    sample: Sample,
    animation: Option<(Instant, Animation)>,
    outgoing: Option<Content>,
    pill_border: styles::BorderFade,
    panel_height: Option<(Stage, f32)>,
    /// What the panel in view adds to its rows' laid-out height: once before and once after rounding.
    rows: Cell<Option<(Stage, f32, f32)>>,
    /// The pointer in surface coordinates while it is over the input region.
    pointer: Option<(f32, f32)>,
    hovered: bool,
    /// Runs while the pointer may still come back from a tray menu that closed.
    uncovered: Option<Task>,
    /// Move keyboard focus off the page's controls on the next frame.
    blur: bool,
    volume_draft: Option<(controls::VolumeHold, Task)>,
    calendar_day: Option<glib::DateTime>,
    /// The notification history as drawn, in surface coordinates.
    history: Live<[f32; 4]>,
    spectrum: visuals::Reveal,
    spectrum_hide: Option<Task>,
    wave_epoch: Instant,
    wave_frame: rune::LiveRev,
    clock: String,
    date: String,
    clock_task: Option<Task>,
    /// Repaints history times every 30 s; exists only while rows are visible.
    history_tick: Option<Task>,
}

/// Starting frame for a standalone launcher on an output without an island.
pub(super) fn launcher_origin(config: &AppConfig, monitor: &str, output: Size) -> (f32, Size) {
    let layout = Layout::new(config, monitor, output);
    let frame = layout.target(&Content::Pill(Header::default()), None);
    (layout.scaled(16.), frame.extent())
}

pub(super) fn desktop_top_inset(config: &AppConfig, monitor: &str, output: Size) -> f32 {
    let layout = Layout::new(config, monitor, output);
    layout
        .layer_zone()
        .max(layout.shadow_headroom() + layout.scaled(48.))
}

fn placement(layout: &Layout) -> OverlayPlacement {
    OverlayPlacement::Edge {
        edge: ScreenEdge::Top,
        margin: layout.layer_top(),
        align: Align::Center,
        inset: 0.,
    }
}

fn zone(layout: &Layout) -> ExclusiveZone {
    match layout.layer_zone() {
        zone if zone > 0. => ExclusiveZone::Reserve(zone as u32),
        0. => ExclusiveZone::None,
        _ => ExclusiveZone::Ignore,
    }
}

pub(super) fn open(output: &Output, monitor: &str, config: &AppConfig) -> Surface<Island> {
    let layout = Layout::new(config, monitor, output.size.into());
    let size = layout.backing_extent();
    let spec = layers::role_spec(
        "mithshell-island",
        &output.id,
        placement(&layout),
        size.into(),
    )
    .exclusive_zone(zone(&layout));
    Surface::open(
        spec,
        Island::new(output, monitor, config, layout, size, None),
    )
}

pub(super) fn open_column(output: &Output, monitor: &str, config: &AppConfig) -> Surface<Island> {
    let mut layout = Layout::new(config, monitor, output.size.into());
    let (size, placement) = column::geometry(&mut layout, config.overview);
    let backing = (column::margin(&layout) + size.width, size.height);
    let spec = layers::spec("mithshell-overview-column", &output.id, placement, backing)
        .wayland_layer(WaylandLayer::Overlay);
    let column = column::Column::new(config);
    Surface::open(
        spec,
        Island::new(output, monitor, config, layout, size, Some(column)),
    )
}

impl Island {
    fn new(
        output: &Output,
        monitor: &str,
        config: &AppConfig,
        layout: Layout,
        size: Size,
        column: Option<column::Column>,
    ) -> Self {
        let model = ui::model();
        let state = model.read();
        let spectrum = visuals::Reveal::new(circle_playing(&state, config));
        let content = Content::read(&state, monitor, None, config, false, false, spectrum.target);
        let sample = Sample::settled(layout.styled_target(&content, None), content.stage());
        Self {
            me: None,
            host: Host::default(),
            fullscreen_osd: FullscreenOsd::new(output.clone(), config),
            circles: None,
            output: output.clone(),
            monitor: monitor.into(),
            tray_ui: Rc::new(RefCell::new(TrayUi::new(column.is_some()))),
            column,
            layout,
            config: config.clone(),
            launcher: None,
            launcher_wide: false,
            selected_service: None,
            tab: None,
            osd: None,
            content,
            colors: Colors::from(&*styles::palette()),
            size,
            sample,
            animation: None,
            outgoing: None,
            pill_border: Default::default(),
            panel_height: None,
            rows: Cell::default(),
            pointer: None,
            hovered: false,
            uncovered: None,
            blur: false,
            volume_draft: None,
            calendar_day: None,
            history: Live::new([0.; 4]),
            spectrum,
            spectrum_hide: None,
            wave_epoch: Instant::now(),
            wave_frame: Default::default(),
            clock: String::new(),
            date: String::new(),
            clock_task: None,
            history_tick: None,
        }
    }

    fn me(&self) -> &Me<Self> {
        self.me.as_ref().expect("the island is attached")
    }

    /// The surface's root font size.
    pub(super) fn rem(&self) -> f32 {
        self.layout.scaled(16.)
    }

    pub(super) fn output(&self) -> &Output {
        &self.output
    }

    pub(super) fn resize_for_output(&mut self, output: (f32, f32)) {
        let output = Size::from(output);
        if self.layout.output == output {
            return;
        }
        self.output.size = output.into();
        self.layout = Layout::new(&self.config, &self.monitor, output);
        self.size = self.layout.backing_extent();
        if let Some(launcher) = &self.launcher {
            launcher.borrow_mut().set_rem(self.rem());
        }
        let surface = self.me().surface();
        surface.resize(self.size.into());
        surface.set_placement(Some(placement(&self.layout)));
        surface.set_exclusive_zone(zone(&self.layout));
        // Remeasure the current page at its new width.
        self.panel_height = None;
        self.animation = None;
        self.outgoing = None;
        self.sample = Sample::settled(self.target(), self.content.stage());
        self.apply_frame();
    }

    /// Output-local logical bounds used by side modules. Their vertical
    /// anchor stays at the resting header as the main panel rolls out.
    pub(super) fn central_bounds(&self) -> Rect {
        rect(
            (self.layout.output.width - self.sample.frame.width) / 2.,
            self.layout.top,
            self.sample.frame.width,
            self.layout.scaled(32.),
        )
    }

    /// Slide the overview's column out. Returns how long that takes.
    pub(super) fn close_column(&mut self) -> Duration {
        self.column
            .as_mut()
            .map_or(Duration::ZERO, column::Column::close)
    }

    pub(super) fn hardware_visible(&self) -> bool {
        matches!(self.content, Content::Peek(..) | Content::Dashboard(..))
    }

    /// A side module took or released the keyboard.
    pub(super) fn circle_changed(&mut self) {
        self.sync_layers();
    }

    pub(super) fn select_media_service(&mut self, service: &str) {
        let known = ui::model()
            .read()
            .media
            .as_ref()
            .is_some_and(|m| m.players.iter().any(|p| p.service == service));
        if known && self.selected_service.as_deref() != Some(service) {
            self.selected_service = Some(service.to_owned());
            self.refresh();
        }
    }

    /// The launcher owns its entry and session across embed and detach.
    pub(super) fn set_launcher(&mut self, view: Option<Rc<RefCell<SearchView>>>) {
        self.launcher = view;
        self.launcher_wide = false;
        self.hovered = false;
        self.show(Page::Compact);
    }

    /// `view` closed or moved to another surface. A newer launcher stays.
    pub(super) fn remove_launcher(&mut self, view: &Rc<RefCell<SearchView>>) {
        if self
            .launcher
            .as_ref()
            .is_some_and(|shown| Rc::ptr_eq(shown, view))
        {
            self.set_launcher(None);
        }
    }

    /// Keeps the island above windows next to an independent launcher.
    pub(super) fn companion(&self) -> layers::Companion {
        self.host.companion(|island| &mut island.host)
    }

    /// The launcher's preview pane opened or closed; resize the face around it.
    pub(super) fn set_launcher_wide(&mut self, wide: bool) {
        if self.launcher.is_some() && self.launcher_wide != wide {
            self.launcher_wide = wide;
            self.refresh();
        }
    }

    pub(super) fn debug_state(&self) -> serde_json::Value {
        let frame = self.layout.feedback_frame(self.sample.frame, &self.content);
        let stage = self.content.stage();
        let opacity = |includes: fn(Stage) -> bool| {
            let old = self
                .outgoing
                .as_ref()
                .filter(|c| includes(c.stage()))
                .map_or(0., |_| self.sample.outgoing);
            old.max(if includes(stage) {
                self.sample.incoming
            } else {
                0.
            })
        };
        let compact = if self.persistent_header() {
            1.
        } else {
            opacity(Stage::persistent)
        };
        let media_header = self.content.header().is_some_and(|header| header.playing);
        let media = if stage == Stage::Peek && media_header {
            1.
        } else {
            opacity(|s| s == Stage::Media)
        };
        let panel = opacity(Stage::panel);
        let osd = opacity(|s| s == Stage::Osd);
        let model = ui::model();
        let state = model.read();
        let tray = self
            .content
            .header()
            .is_some_and(|header| !header.tray.is_empty());
        let (_, viewport) = self.layout.parts(frame, self.size);
        let [x, y, width, height] = self.history.get();
        let history = rect(x, y, width, height);
        let playing = state.media.as_ref().filter(|m| {
            m.status == crate::state::PlaybackStatus::Playing
                && !self
                    .config
                    .circles
                    .contains(crate::config::CircleModule::Media)
        });
        let whole = |n: f32| n.round() as i32;
        json!({
            "view": self.content.name(), "scale": self.layout.scale,
            "width": whole(frame.width), "height": whole(frame.height), "y": whole(frame.y.round() + self.layout.shadow_headroom()),
            "surface_width": whole(self.size.width), "surface_height": whole(self.size.height),
            "renderer": "Rune/Vulkan",
            "compact_visible": compact > 0., "compact_opacity": compact, "date_opacity": self.sample.date,
            "media_visible": media > 0., "media_opacity": media, "media_playing": playing.is_some(),
            "media_title": playing.map_or("", |m| m.title.as_str()), "selected_media_service": self.selected_service,
            "dashboard_visible": panel > 0., "dashboard_opacity": panel, "hardware_visible": self.hardware_visible(),
            "weather_visible": opacity(|s| s == Stage::Weather) > 0.,
            "search_connected": state.tarragon_connected,
            "osd_visible": osd > 0., "osd_opacity": osd,
            "osd_overlay_visible": self.fullscreen_osd.visible(),
            "notification_visible": opacity(|s| s == Stage::Notification) > 0.,
            "notification_history_visible": opacity(|s| s == Stage::Dashboard) > 0. && viewport.intersects(&history),
            "tray_item_count": state.tray.len(), "tray_menu_open": self.tray_ui.borrow().menu_open(),
            "tray_hovered": self.hovered && matches!(stage, Stage::Idle | Stage::Peek | Stage::Media),
            "tray_visible": tray && stage.persistent() && !media_header, "tray_visible_media": tray && media_header,
            "circles": self.circles.as_ref().map_or_else(|| json!({}), Circles::status),
            "pointer_in_hover_region": self.hovered, "transition_active": self.animation.is_some(),
            "calendar_date": self.calendar_day.as_ref().map(|d| d.ymd()),
            "visualizer_visible": self.content.header().is_some_and(|h| h.levels.is_some() && (h.playing || self.spectrum.amount(Instant::now()) > 0.)),
            "battery_wave_visible": self.config.battery.wave && self.content.header().is_some_and(|h| h.battery.is_some_and(|p| p > 0)),
        })
    }

    pub(super) fn show(&mut self, page: Page) {
        if locked() && !matches!(page, Page::Compact) {
            return;
        }
        // Dropping the task cancels the old deadline, including on explicit navigation.
        self.osd = None;
        match page {
            Page::Compact => self.tab = None,
            Page::Dashboard => self.tab = Some(Tab::Dashboard),
            Page::Weather => self.tab = Some(Tab::Weather),
            Page::Osd {
                state,
                launcher_open,
            } => {
                let fullscreen = ui::model()
                    .read()
                    .hyprland
                    .monitor(&self.monitor)
                    .is_some_and(|m| m.fullscreen);
                let timeout = Duration::from_millis(state.timeout_ms);
                self.fullscreen_osd
                    .select(fullscreen, launcher_open, Instant::now() + timeout);
                let expire = self.me().after(timeout, |island, _| island.dismiss_osd());
                self.osd = Some((state, expire));
            }
        }
        if self.tab.is_some() && self.osd.is_none() {
            self.blur = true;
        }
        self.refresh();
    }

    pub(super) fn lock_changed(&mut self) {
        let locked = locked();
        if locked {
            self.tray_ui.borrow_mut().dismiss();
            self.volume_draft = None;
            self.hovered = false;
            self.blur = true;
            self.show(Page::Compact);
            self.finish_animation();
            self.outgoing = None;
        } else {
            self.refresh();
        }
        self.apply_frame();
        if let Some(circles) = &mut self.circles {
            circles.lock_changed(locked);
        }
    }

    pub(super) fn toggle(&mut self) {
        self.show(if self.tab.is_some() {
            Page::Compact
        } else {
            Page::Dashboard
        });
    }

    fn dismiss_osd(&mut self) {
        self.osd = None;
        self.refresh();
    }

    /// Read the model again. Returns whether the island looks different.
    fn refresh(&mut self) -> bool {
        if self.column.is_some() {
            return self.refresh_column();
        }
        self.sync_spectrum();
        let colors = Colors::from(&*styles::palette());
        let face = self.osd.as_ref().map(|(osd, _)| OsdFace::new(osd, colors));
        let extent = face.map_or(self.size, |face| {
            self.layout.target(&Content::Osd(face), None).extent()
        });
        let separate = self.fullscreen_osd.sync(
            &self.monitor,
            face,
            extent,
            self.layout.top,
            self.layout.scaled(16.),
        );
        let model = ui::model();
        let state = model.read();
        let selected = state
            .media
            .as_ref()
            .map(|m| content::selected_service(m, self.selected_service.as_deref()));
        let selection_changed = selected != self.selected_service.as_deref();
        if selection_changed {
            self.selected_service = selected.map(str::to_owned);
        }
        let menu_open = self.tray_ui.borrow().menu_open_on(self.me().surface());
        let mut content = if let Some(notice) = notices::pill(&self.monitor).filter(|p| !p.overlay)
        {
            Content::Notification(notice)
        } else if let Some(face) = face.filter(|_| !separate) {
            Content::Osd(face)
        } else if let Some(view) = &self.launcher {
            Content::Search(view.clone(), self.launcher_wide)
        } else {
            Content::read(
                &state,
                &self.monitor,
                self.tab,
                &self.config,
                self.hovered,
                menu_open,
                self.spectrum.target || self.spectrum.amount(Instant::now()) > 0.,
            )
        };
        drop(state);
        if let Content::Dashboard(_, data) = &mut content {
            data.inhibition = panel::inhibition();
        }
        if let Some(circles) = &mut self.circles {
            circles.select_media(self.selected_service.as_deref());
        }
        // Pill and peek share the header buttons; the dashboard has its own tray.
        let remaining_buttons: &[_] = match (&self.content, &content) {
            (Content::Dashboard(..), Content::Dashboard(_, data)) => &data.tray,
            (Content::Pill(_) | Content::Peek(..), Content::Pill(h) | Content::Peek(h, _)) => {
                &h.tray
            }
            _ => &[],
        };
        let mut tray = self.tray_ui.borrow_mut();
        if tray.island_menu_retired(self.me().surface(), remaining_buttons) {
            tray.dismiss();
        }
        drop(tray);
        let stage = content.stage();
        let from = self.content.stage();
        let changed = content != self.content || colors != self.colors;
        self.colors = colors;
        let old = std::mem::replace(&mut self.content, content);
        if from != stage
            && stage == Stage::Search
            && let Some(view) = &self.launcher
        {
            view.borrow_mut().shown();
        }
        self.sync_clock();
        self.sync_history_tick(self.content.shows_history());
        if from != stage {
            // A reversal before content-in starts keeps the face that's still visible.
            if self.sample.incoming > 0. || self.outgoing.is_none() {
                // Never mount a detached launcher in both windows.
                let detached =
                    matches!(&old, Content::Search(view, _) if !view.borrow().is_closed());
                self.outgoing = (!detached).then_some(old);
            } else {
                self.sample.incoming = self.sample.outgoing;
            }
            if stage == Stage::Search {
                // Two launchers would show the surface's one text field.
                self.outgoing.take_if(|old| old.stage() == Stage::Search);
            }
        }
        let moved = self.retarget(from);
        if !moved {
            self.sync_layers();
        }
        moved || changed || selection_changed
    }

    fn sync_history_tick(&mut self, visible: bool) {
        if !visible {
            self.history_tick = None;
        } else if self.history_tick.is_none() {
            self.history_tick = Some(self.me().after(Duration::from_secs(30), |island, _| {
                island.history_tick = None;
                island.sync_history_tick(true);
            }));
        }
    }

    fn sync_spectrum(&mut self) {
        let active = circle_playing(&ui::model().read(), &self.config);
        let shell = &self.config.shell;
        let duration = Duration::from_millis(
            motion::auxiliary_duration_ms(
                shell.motion,
                !ui::reduce_motion(),
                shell.animation_ms,
                280,
            )
            .into(),
        );
        if active {
            self.spectrum_hide = None;
            self.spectrum.set(true, Instant::now(), duration);
        } else if self.spectrum.target && self.spectrum_hide.is_none() {
            // A short pause or a playing-first source handoff must not
            // repeatedly collapse and expand the resting pill.
            let hide = self
                .me()
                .after(Duration::from_millis(500), move |island, _| {
                    island.spectrum.set(false, Instant::now(), duration);
                    island.spectrum_hide = Some(island.me().after(duration, |island, _| {
                        island.spectrum_hide = None;
                        island.refresh();
                    }));
                    island.refresh();
                });
            self.spectrum_hide = Some(hide);
        }
    }

    fn target(&self) -> Frame {
        let height = self
            .panel_height
            .filter(|(stage, _)| *stage == self.content.stage())
            .map(|(_, h)| h);
        self.layout.styled_target(&self.content, height)
    }

    /// Take the laid-out height of the panel's rows. Whether it changed the target.
    fn measured(&mut self, (stage, inner, outer): (Stage, f32, f32), height: f32) -> bool {
        let height = Some((stage, (height + inner).ceil() + outer));
        if self.content.stage() != stage || self.panel_height == height {
            return false;
        }
        self.panel_height = height;
        self.retarget(stage);
        true
    }

    fn persistent_header(&self) -> bool {
        self.content.stage().persistent() && self.animation.as_ref().is_none_or(|(_, a)| a.roll)
    }

    fn decorative_motion(&self) -> bool {
        let shell = &self.config.shell;
        !ui::reduce_motion()
            && shell
                .motion
                .map_or(shell.animation_ms > 0, |m| m.duration_scale > 0.)
    }

    fn retarget(&mut self, from: Stage) -> bool {
        let stage = self.content.stage();
        let target = self.target();
        if from == stage {
            if let Some((_, animation)) = &mut self.animation {
                if animation.target == target {
                    return false;
                }
                // Measuring newly mapped content must not restart the fade.
                if animation.target.width == target.width && stage.panel() {
                    animation.target = target;
                    self.apply_frame();
                    return true;
                }
            } else if self.sample.frame == target {
                return false;
            }
        }
        let animation = Animation::new(
            self.sample,
            target,
            from,
            stage,
            &self.config.shell,
            !ui::reduce_motion(),
        );
        if animation.duration.is_zero() {
            self.animation = None;
            self.outgoing = None;
            self.sample = Sample::settled(target, stage);
        } else {
            self.sample = animation.sample(Duration::ZERO);
            self.animation = Some((Instant::now(), animation));
        }
        self.apply_frame();
        true
    }

    fn finish_animation(&mut self) {
        if let Some((_, animation)) = self.animation.take() {
            self.sample = Sample::settled(animation.target, animation.stage);
            self.outgoing = None;
            self.apply_frame();
        }
    }

    /// The painted frame moved.
    fn apply_frame(&mut self) {
        // A region that shrinks past the pointer delivers no leave; drop hover ourselves.
        if self.hovered && !locked() && !self.covered() && !self.pointer_over(&self.input_region())
        {
            self.hovered = false;
            self.refresh();
        }
        self.sync_layers();
    }

    fn pointer_over(&self, region: &[Rect]) -> bool {
        self.pointer
            .is_some_and(|(x, y)| region.iter().any(|r| r.contains(x, y)))
    }

    /// A tray menu and what catches the presses beside it take the pointer from the island, which
    /// stays as it was meanwhile.
    fn covered(&self) -> bool {
        self.uncovered.is_some() || self.tray_ui.borrow().menu_open()
    }

    fn input_region(&self) -> Vec<Rect> {
        let stage = self.content.stage();
        self.layout.input(
            self.layout.feedback_frame(self.sample.frame, &self.content),
            self.size,
            stage.persistent(),
            stage == Stage::Peek,
        )
    }

    /// The pointer moved over the island, or left it.
    fn set_pointer(&mut self, pointer: Option<(f32, f32)>) -> bool {
        let inside = pointer.is_some();
        self.pointer = pointer;
        if self.column.is_some() || self.hovered == inside || !inside && self.covered() {
            return false;
        }
        // The surface shrinks under a stationary pointer without a leave, so motion
        // reported while it changes size can only start hover from the pill row.
        let (header, _) = self.layout.parts(
            self.layout.feedback_frame(self.sample.frame, &self.content),
            self.size,
        );
        // A peek card shrinking back is still the pointer's: let it re-peek from the card.
        let peek_exit = self.animation.as_ref().is_some_and(|(_, a)| a.peek_exit);
        if inside
            && (self.animation.is_some() || self.content.stage() == Stage::Search)
            && !self.pointer_over(&[header])
            && !(peek_exit && self.pointer_over(&self.input_region()))
        {
            return false;
        }
        self.hovered = inside;
        self.refresh()
    }

    fn sync_clock(&mut self) {
        if self.content.header().is_none() {
            self.clock_task = None;
        } else if self.clock_task.is_none() {
            (self.clock, self.date) = local_clock();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let remaining = Duration::from_secs(60 - now.as_secs() % 60)
                - Duration::from_nanos(u64::from(now.subsec_nanos()));
            self.clock_task = Some(self.me().after(remaining, |island, _| {
                island.clock_task = None;
                island.sync_clock();
            }));
        }
    }

    fn header(&self, me: &Me<Self>, header: &Header, expanded: bool) -> El {
        const CONTENT: &str = "box.island-surface button.compact-pill box.compact-content";
        // The compact GTK row has a workspace box, a clock/date box, then
        // the battery label. Preserve that order in the semantic CSS paths.
        const CLOCK: &str = "box.island-surface button.compact-pill box.compact-content box+box";
        let colors = self.colors;
        let rem = self.rem();
        let monitor = self.monitor.clone();
        let dots = rune::row()
            .items_center()
            .on_wheel(me.on_with(|island, event, _| {
                island.scroll_workspace(&event);
                true
            }))
            .children(
                header
                    .dots
                    .iter()
                    .map(|chip| self.workspace(me, chip, true)),
            );
        let mut row = styles::apply(
            CONTENT,
            rune::row()
                .key("island-header")
                .items_center()
                .gap(rem * 0.5)
                .px(rem * 0.75)
                .w_full()
                .h_full(),
        )
        .role("button")
        .label(if expanded {
            "Close dashboard"
        } else {
            "Open dashboard"
        })
        .expanded(expanded)
        .cursor(rune::Cursor::Pointer)
        // Inside, as the pill clips its content.
        .focus_ring(1., -1., colors.primary.into())
        .focus_ring_radius(self.sample.frame.radius)
        .on_press(move |_: &mut ui::State| {
            super::request_from_island(IpcCommand::Toggle {
                monitor: MonitorTarget::Named(monitor.clone()),
            });
        })
        .child(dots);
        let clock = format!("{CLOCK} label.compact-clock");
        let text =
            |path: &str, content: &str, color| styles::label(path, content, rem * 0.8, 400., color);
        if header.playing {
            let mut media =
                panel::row(rem)
                    .grow(1.)
                    .shrink()
                    .on_wheel(me.on_with(|island, event, _| {
                        island.scroll_volume(&event);
                        true
                    }));
            if let Some(name) = header.app_icon.as_deref() {
                media = media.child(
                    super::icons::foreign(
                        Some(name),
                        Icon::Executable,
                        self.layout.scaled(16.),
                        colors.text,
                    )
                    .el(),
                );
            }
            if let Some(levels) = header.levels {
                media = media.child(visuals::spectrum(levels, 1., colors, self.layout.scale));
            }
            media = media.child(
                text(CONTENT, &header.caption, colors.text)
                    .grow(1.)
                    .truncate(),
            );
            if header.other_sources > 0 {
                let more = format!("+{}", header.other_sources);
                media = media.child(text(CONTENT, &more, colors.muted));
            }
            row = row.child(media);
        }
        let mut time = rune::row().center().gap(rem * 0.5).child(styles::label(
            &clock,
            self.clock.as_str(),
            rem * 0.8,
            700.,
            colors.tertiary,
        ));
        if header.caption.is_empty() {
            time = time.grow(1.).shrink();
        }
        if let Some(levels) = header.levels.filter(|_| !header.playing) {
            time = time.child(visuals::spectrum(
                levels,
                self.spectrum.amount(Instant::now()),
                colors,
                self.layout.scale,
            ));
        }
        if self.sample.date > 0. {
            let path = format!("{clock}+box.compact-date label");
            time = time.child(
                text(&path, &self.date, colors.muted)
                    .truncate()
                    .opacity(self.sample.date),
            );
        }
        row = row.child(time);
        if let Some(percent) = header.battery.filter(|_| !header.playing) {
            let path = format!("{CONTENT} box+box+label.compact-battery");
            row = row.child(text(&path, &format!("{percent}%"), colors.muted));
        }
        if !header.tray.is_empty() {
            let size = self.layout.scaled(14.4);
            let buttons = header.tray.iter().map(|item| {
                TrayUi::button(&self.tray_ui, me.surface(), item, size, colors.text, None)
            });
            row = row.child(
                TrayUi::scroll("header-tray", buttons, self.layout.scale, colors)
                    .max_w(self.layout.scaled(120.)),
            );
        }
        row
    }

    fn icon_button(&self, label: &str, icon: Icon) -> El {
        self.icon_toggle(label, icon, false)
    }

    fn icon_toggle(&self, label: &str, icon: Icon, pressed: bool) -> El {
        let (bg, fg) = (self.colors.primary, self.colors.on_primary);
        let button = kit::control(label, self.colors, self.rem())
            .hover_fill(bg.into())
            .help(label);
        let button = if pressed {
            button.fill(bg.into())
        } else {
            button
        };
        button.child(
            super::icons::chrome(
                icon,
                self.config.icons.style,
                self.layout.scaled(16.),
                if pressed { fg } else { self.colors.text },
            )
            .el(),
        )
    }

    fn workspace(&self, me: &Me<Self>, chip: &Chip, dot: bool) -> El {
        let id = chip.id;
        let monitor = chip.monitor.clone();
        let colors = self.colors;
        let rem = self.rem();
        let mut path = if dot {
            "box.island-surface button.compact-pill button.workspace-dot"
        } else {
            "box.island-surface box.island-panel-viewport box.dashboard-content button.workspace-button"
        }
        .to_owned();
        if chip.occupied {
            path.push_str(".occupied");
        }
        if chip.active {
            path.push_str(".active");
        }
        let button = rune::row()
            .key(chip.name.as_str())
            .role("button")
            .label(format!(
                "Workspace {}{}",
                chip.name,
                if chip.active { ", active" } else { "" }
            ))
            .help(format!("Workspace {}", chip.name))
            .focus_ring(1., 0., colors.primary.into())
            .center()
            .cursor(rune::Cursor::Pointer)
            .on_press(me.on(move |island, _| {
                switch_workspace(monitor.clone(), id, island.monitor.clone());
            }));
        if dot {
            let height = rem * 0.44;
            let mark = rune::el()
                .size(if chip.active { rem * 1.19 } else { height }, height)
                .radius(height / 2.);
            button
                .hover_fill(colors.raised.into())
                .radius(rem * 1.65 / 2.)
                .px(rem * 0.16)
                .h(rem * 1.65)
                .child(styles::apply(&path, mark))
        } else {
            let button = button
                .radius(rem * 0.9)
                .min_w(rem * 2.)
                .px(rem * 0.5)
                .h(rem * 1.8)
                .max_w(rem * 7.);
            styles::hover(&path, button).child(
                // Its own node, as the button's path would paint the button's box again.
                styles::text(&format!("{path} text"), chip.name.as_str(), rem * 0.8).truncate(),
            )
        }
    }
}

fn locked() -> bool {
    ui::model().read().locked
}

fn switch_workspace(dispatch_monitor: String, id: i64, feedback: String) {
    let Some(permit) = super::action_permit() else {
        return;
    };
    ui::work(move || {
        match hyprland::switch_workspace_if(&dispatch_monitor, id, &|| permit.is_current()) {
            Ok(()) if permit.is_current() => super::workspace_feedback(feedback, id, permit),
            Err(error) => log::warn!("workspace switch failed: {error:#}"),
            Ok(()) => {}
        }
    });
}

fn circle_playing(state: &ShellState, config: &AppConfig) -> bool {
    config.media.visualizer
        && config.circles.contains(crate::config::CircleModule::Media)
        && state
            .media
            .as_ref()
            .is_some_and(|m| m.status == crate::state::PlaybackStatus::Playing)
}

fn local_clock() -> (String, String) {
    let now = glib::DateTime::now_local().ok();
    let format = |pattern| {
        now.as_ref()
            .and_then(|d| d.format(pattern).ok())
            .map(|s| s.to_string())
    };
    (
        format("%H:%M").unwrap_or_else(|| "--:--".into()),
        format("%a / %-d %b").unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_launcher_and_desktop_inset_use_target_scale() {
        let mut config = AppConfig::default();
        config.shell.scale = 1.;
        config.shell.monitor_scales.insert("DP-2".into(), 1.5);
        let output = size(1920., 1080.);
        assert_eq!(launcher_origin(&config, "DP-1", output).0, 16.);
        assert_eq!(launcher_origin(&config, "DP-2", output).0, 24.);
        assert_eq!(desktop_top_inset(&config, "DP-2", output), 81.);
    }

    #[test]
    fn expanded_width_matches_gtk_at_auto_and_explicit_scales() {
        let page = Content::Weather(Header::default(), None, false);
        let mut config = AppConfig::default();
        let output = size(3840., 2160.);
        let width = |config: &AppConfig, output| {
            Layout::new(config, "DP-1", output)
                .target(&page, None)
                .width
        };
        assert_eq!(width(&config, output), 704.);
        config.shell.scale = 2.;
        assert_eq!(width(&config, output), 866.);
        assert_eq!(width(&config, size(640., 480.)), 640.);
    }

    #[test]
    fn compact_input_does_not_cover_corners_or_the_closed_dashboard() {
        let layout = Layout::new(&AppConfig::default(), "DP-1", size(1920., 1080.));
        let frame = Frame {
            width: 224.,
            height: 32.,
            y: 0.,
            header: 32.,
            radius: 16.,
            panel_top_radius: 0.,
            panel_bottom_radius: 30.,
        };
        let region = layout.input(frame, frame.extent(), true, false);
        let accepts = |x, y| {
            region
                .iter()
                .any(|r| r.contains(x, y + layout.shadow_headroom()))
        };
        assert!(accepts(1., 16.) && accepts(112., 1.) && accepts(112., 31.));
        assert!(!accepts(0., 0.) && !accepts(223., 31.) && !accepts(112., 60.));
    }

    #[test]
    fn peek_unrolls_behind_the_header_and_leaves_its_shoulders_click_through() {
        let mut config = AppConfig::default();
        config.shell.motion = Some(crate::config::MotionConfig::default());
        let layout = Layout::new(&config, "DP-1", size(1024., 220.));
        let peek = Content::Peek(Header::default(), Default::default());
        let frame = layout.target(&peek, Some(270.));
        assert_eq!(frame.width, 500.);
        assert_eq!(frame.y, 6.);
        assert!(frame.extent().height + layout.top < layout.output.height);
        let region = layout.input(frame, frame.extent(), true, true);
        let accepts = |x, y| {
            region
                .iter()
                .any(|r| r.contains(x, y + layout.shadow_headroom()))
        };
        assert!(accepts(250., 0.) && accepts(5., 20.) && accepts(250., 100.));
        assert!(!accepts(5., 100.) && !accepts(499., 70.));
    }
}
