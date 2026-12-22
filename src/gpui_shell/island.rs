//! One top-anchored layer surface per output. Pages share a backing extent
//! while their paint and input region animate in surface-local coordinates.

mod calendar;
mod column;
mod content;
mod controls;
mod geometry;
mod host;
pub(super) use crate::motion;
mod panel;
mod presentation;
mod transition;
mod visuals;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use gpui::{
    AnyView, App, Bounds, Context, DisplayId, Div, ElementId, Entity, FocusHandle, FontWeight,
    KeyDownEvent, MouseButton, Pixels, Role, ScrollHandle, SharedString, Size, Stateful,
    Subscription, Task, Window, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    point,
    prelude::*,
    px, relative, rems, size,
};

use super::{
    ShellState,
    circles::Circles,
    icons::{self, Icon},
    launcher::SearchView,
    layers::{self, FullscreenOsd, LayerHandle, LayerHost, LayerView},
    notices, styles,
    tray_ui::TrayUi,
};
use crate::{
    config::AppConfig,
    hyprland,
    ipc::{IpcCommand, MonitorTarget, OsdKind},
    state::OsdState,
};
pub(super) use content::Colors;
use content::{Chip, Content, Header};
pub(super) use geometry::rounded_region;
use geometry::{Frame, Layout};
use presentation::OsdFace;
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
    column: Option<column::Column>,
    layer: LayerHost<Self>,
    fullscreen_osd: FullscreenOsd<OsdFace>,
    circles: Option<Entity<Circles>>,
    monitor: String,
    model: Entity<ShellState>,
    locked: Rc<Cell<bool>>,
    tray_ui: Entity<TrayUi>,
    layout: Layout,
    config: AppConfig,
    launcher: Option<Entity<SearchView>>,
    launcher_wide: bool,
    selected_service: Option<String>,
    tab: Option<Tab>,
    osd: Option<(OsdState, Task<()>)>,
    content: Content,
    colors: Colors,
    size: Size<Pixels>,
    sample: Sample,
    animation: Option<(Instant, Animation, Task<()>)>,
    outgoing: Option<Content>,
    pill_border: RefCell<styles::ColorTransition>,
    panel_height: Option<(Stage, Pixels)>,
    hovered: bool,
    frame_pending: bool,
    focus: FocusHandle,
    volume_draft: Option<(controls::VolumeHold, Task<()>)>,
    volume_drag: Option<controls::Drag>,
    history_scroll: ScrollHandle,
    tray_scroll: ScrollHandle,
    setting_brightness: bool,
    tabs_focus: [FocusHandle; 2],
    calendar_day: Option<glib::DateTime>,
    calendar_focus: FocusHandle,
    spectrum: visuals::Reveal,
    spectrum_hide: Option<Task<()>>,
    wave_epoch: Instant,
    clock: String,
    date: String,
    clock_task: Option<Task<()>>,
    /// Repaints history times every 30 s; exists only while rows are visible.
    history_tick: Option<Task<()>>,
    subscriptions: Vec<Subscription>,
}

/// Starting frame for a standalone launcher on an output without an island.
pub(super) fn launcher_origin(
    config: &AppConfig,
    monitor: &str,
    output: Size<Pixels>,
) -> (Pixels, Size<Pixels>) {
    let layout = Layout::new(config, monitor, output);
    let frame = layout.target(&Content::Pill(Header::default()), None);
    (layout.scaled(16.), frame.extent())
}

pub(super) fn open(
    cx: &mut App,
    display: DisplayId,
    monitor: String,
    config: &AppConfig,
    model: Entity<ShellState>,
) -> Result<LayerHandle<Island>> {
    open_surface(cx, display, monitor, config, model, false)
}
pub(super) fn open_column(
    cx: &mut App,
    display: DisplayId,
    monitor: String,
    config: &AppConfig,
    model: Entity<ShellState>,
) -> Result<LayerHandle<Island>> {
    open_surface(cx, display, monitor, config, model, true)
}
fn open_surface(
    cx: &mut App,
    display: DisplayId,
    monitor: String,
    config: &AppConfig,
    model: Entity<ShellState>,
    overview: bool,
) -> Result<LayerHandle<Island>> {
    let output = super::Outputs::logical_size(display, cx).context("island output disconnected")?;
    let mut layout = Layout::new(config, &monitor, output);
    let config = config.clone();
    let state = model.read(cx);
    let locked = state.locked.clone();
    let spectrum = visuals::Reveal::new(circle_playing(state, &config));
    let content = Content::read(
        state,
        &monitor,
        None,
        &config,
        false,
        false,
        spectrum.target,
    );
    let colors = Colors::from(styles::palette(cx));
    let sample = Sample::settled(layout.styled_target(&content, None, cx), content.stage());
    let (size, layer) = if overview {
        column::geometry(&mut layout, config.overview)
    } else {
        (
            layout.backing_extent(),
            LayerShellOptions {
                namespace: "mithshell-island".into(),
                layer: Layer::Top,
                anchor: Anchor::TOP,
                margin: Some((layout.layer_top(), px(0.), px(0.), px(0.))),
                exclusive_zone: Some(layout.layer_zone()),
                keyboard_interactivity: KeyboardInteractivity::None,
                ..Default::default()
            },
        )
    };
    let tray_ui = cx.new(|cx| TrayUi::new(model.clone(), overview, cx));
    let column = overview.then(|| column::Column::new(&config, &model, cx));
    let circles = if overview {
        None
    } else {
        Circles::new(
            display,
            monitor.clone(),
            model.clone(),
            tray_ui.clone(),
            &config,
            cx,
        )
    };
    let window = cx.open_window(
        LayerHost::<Island>::options(display, size, layer.clone(), cx)?,
        move |window, cx| {
            cx.new(|cx: &mut Context<Island>| {
                let mut island = Island {
                    column,
                    layer: LayerHost::new(display, layer, window),
                    fullscreen_osd: FullscreenOsd::new(display, &config),
                    circles,
                    monitor,
                    tray_ui,
                    model,
                    locked,
                    layout,
                    config,
                    launcher: None,
                    launcher_wide: false,
                    selected_service: None,
                    tab: None,
                    osd: None,
                    content,
                    colors,
                    size,
                    sample,
                    animation: None,
                    panel_height: None,
                    outgoing: None,
                    pill_border: RefCell::default(),
                    hovered: false,
                    frame_pending: false,
                    focus: cx.focus_handle(),
                    volume_draft: None,
                    volume_drag: None,
                    history_scroll: ScrollHandle::new(),
                    tray_scroll: ScrollHandle::new(),
                    setting_brightness: false,
                    tabs_focus: [cx.focus_handle(), cx.focus_handle()],
                    calendar_day: None,
                    calendar_focus: cx.focus_handle(),
                    spectrum,
                    spectrum_hide: None,
                    wave_epoch: Instant::now(),
                    clock: String::new(),
                    date: String::new(),
                    clock_task: None,
                    history_tick: None,
                    subscriptions: Vec::new(),
                };
                island.attach_layer(window, cx);
                island
            })
        },
    )?;
    Ok(window.read(cx)?.layer.window.clone())
}

pub(super) fn desktop_top_inset(config: &AppConfig, monitor: &str, output: Size<Pixels>) -> Pixels {
    let layout = Layout::new(config, monitor, output);
    layout
        .layer_zone()
        .max(layout.shadow_headroom() + layout.scaled(48.))
}

impl Island {
    pub(super) fn resize_for_output(
        &mut self,
        output: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.layout.output == output {
            return;
        }
        self.layout = Layout::new(&self.config, &self.monitor, output);
        let size = self.layout.backing_extent();
        if size != self.size {
            self.size = size;
            window.resize(size);
        }
        window.set_rem_size(self.layout.scaled(16.));
        self.layer
            .set_top_geometry(self.layout.layer_top(), self.layout.layer_zone(), window);
        // Remeasure the current page at its new width; keep its entities and focus.
        self.panel_height = None;
        self.volume_drag = None;
        self.animation = None;
        self.outgoing = None;
        self.sample = Sample::settled(self.target(cx), self.content.stage());
        self.apply_frame(false, window, cx);
        cx.notify();
    }

    /// Output-local logical bounds used by side modules. Their vertical
    /// anchor stays at the resting header as the main panel rolls out.
    pub(super) fn central_bounds(&self) -> Bounds<Pixels> {
        Bounds::new(
            point(
                (self.layout.output.width - self.sample.frame.width) / 2.,
                self.layout.top,
            ),
            size(self.sample.frame.width, self.layout.scaled(32.)),
        )
    }

    pub(super) fn hardware_visible(&self) -> bool {
        matches!(self.content, Content::Peek(..) | Content::Dashboard(..))
    }

    pub(super) fn selected_media_service(&self) -> Option<&str> {
        self.selected_service.as_deref()
    }

    pub(super) fn select_media_service(
        &mut self,
        service: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .model
            .read(cx)
            .media
            .as_ref()
            .is_some_and(|m| m.players.iter().any(|p| p.service == service))
            && self.selected_service.as_deref() != Some(service)
        {
            self.selected_service = Some(service.to_owned());
            self.refresh(window, cx);
            cx.notify();
        }
    }

    /// The launcher owns its focus, entry and session across embed/detach.
    pub(super) fn set_launcher(
        &mut self,
        view: Option<Entity<SearchView>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.launcher = view;
        self.launcher_wide = false;
        self.hovered = false;
        self.show(Page::Compact, window, cx);
    }

    /// The launcher's preview pane opened or closed; resize the face around it.
    pub(super) fn set_launcher_wide(
        &mut self,
        wide: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.launcher.is_some() && self.launcher_wide != wide {
            self.launcher_wide = wide;
            self.refresh(window, cx);
        }
    }

    pub(super) fn view(&self) -> &'static str {
        self.content.name()
    }

    pub(super) fn debug_state(&self, window: &Window, cx: &App) -> serde_json::Value {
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
        let state = self.model.read(cx);
        let tray = self
            .content
            .header()
            .is_some_and(|header| !header.tray.is_empty());
        let history = self.history_scroll.bounds();
        let (_, viewport) = self.layout.parts(frame, self.size);
        let playing = state.media.as_ref().filter(|m| {
            m.status == crate::state::PlaybackStatus::Playing
                && !self
                    .config
                    .circles
                    .contains(crate::config::CircleModule::Media)
        });
        serde_json::json!({
            "view": self.view(), "scale": self.layout.scale,
            "width": frame.width.round().to_i32(), "height": frame.height.round().to_i32(), "y": (frame.y.round() + self.layout.shadow_headroom()).to_i32(),
            "surface_width": window.viewport_size().width.to_i32(), "surface_height": window.viewport_size().height.to_i32(),
            "renderer": "GPUI/WGPU", "adapter": window.gpu_specs(),
            "compact_visible": compact > 0., "compact_opacity": compact, "date_opacity": self.sample.date,
            "media_visible": media > 0., "media_opacity": media, "media_playing": playing.is_some(),
            "media_title": playing.map_or("", |m| m.title.as_str()), "selected_media_service": self.selected_service,
            "dashboard_visible": panel > 0., "dashboard_opacity": panel, "hardware_visible": self.hardware_visible(),
            "weather_visible": opacity(|s| s == Stage::Weather) > 0.,
            "search_connected": state.tarragon_connected,
            "osd_visible": osd > 0., "osd_opacity": osd,
            "osd_overlay_visible": self.fullscreen_osd.visible(cx),
            "notification_visible": opacity(|s| s == Stage::Notification) > 0.,
            "notification_history_visible": opacity(|s| s == Stage::Dashboard) > 0. && !history.is_empty() && viewport.intersects(&history),
            "tray_item_count": state.tray.len(), "tray_menu_open": self.tray_ui.read(cx).menu_open(),
            "tray_hovered": self.hovered && matches!(stage, Stage::Idle | Stage::Peek | Stage::Media),
            "tray_visible": tray && stage.persistent() && !media_header, "tray_visible_media": tray && media_header,
            "circles": self.circles.as_ref().map_or_else(|| serde_json::json!({}), |circles| circles.read(cx).status(cx)),
            "pointer_in_hover_region": self.hovered, "transition_active": self.animation.is_some(),
            "calendar_date": self.calendar_day.as_ref().map(|d| d.ymd()),
            "visualizer_visible": self.content.header().is_some_and(|h| h.levels.is_some() && (h.playing || self.spectrum.amount(Instant::now()) > 0.)),
            "battery_wave_visible": self.config.battery.wave && self.content.header().is_some_and(|h| h.battery.is_some_and(|p| p > 0)),
        })
    }

    pub(super) fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.locked.get() && !matches!(page, Page::Compact) {
            return;
        }
        let closing_panel = matches!(page, Page::Compact) && self.tab.is_some();
        // Dropping the task cancels the old deadline, including on explicit navigation.
        self.osd = None;
        self.volume_drag = None;
        match page {
            Page::Compact => self.tab = None,
            Page::Dashboard => self.tab = Some(Tab::Dashboard),
            Page::Weather => self.tab = Some(Tab::Weather),
            Page::Osd {
                state,
                launcher_open,
            } => {
                let fullscreen = self
                    .model
                    .read(cx)
                    .hyprland
                    .monitor(&self.monitor)
                    .is_some_and(|m| m.fullscreen);
                let deadline = Instant::now() + Duration::from_millis(state.timeout_ms);
                self.fullscreen_osd
                    .select(fullscreen, launcher_open, deadline);
                let host = self.layer.window.clone();
                let task = cx.spawn(async move |_, cx| {
                    cx.background_executor()
                        .timer(deadline.saturating_duration_since(Instant::now()))
                        .await;
                    let _ = host.get().update(cx, Self::dismiss_osd);
                });
                self.osd = Some((state, task));
            }
        }
        if self.tab.is_some() && self.osd.is_none() {
            window.focus(&self.focus, cx);
        }
        self.refresh(window, cx);
        if closing_panel && self.animation.is_none() && window.is_a11y_active() {
            // Publish an immediate collapse before clients can start walking the old panel.
            window.defer(cx, |window, cx| window.draw(cx).clear(cx));
        }
    }

    pub(super) fn lock_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locked = self.locked.get();
        if locked {
            self.tray_ui.update(cx, TrayUi::dismiss);
            self.volume_draft = None;
            self.hovered = false;
            window.blur(cx);
            self.show(Page::Compact, window, cx);
            self.finish_animation(window, cx);
            self.outgoing = None;
        } else {
            self.refresh(window, cx);
        }
        self.apply_frame(false, window, cx);
        if let Some(circles) = &self.circles {
            circles.update(cx, |circles, cx| circles.lock_changed(locked, cx));
        }
        cx.notify();
    }

    pub(super) fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show(
            if self.tab.is_some() {
                Page::Compact
            } else {
                Page::Dashboard
            },
            window,
            cx,
        );
    }

    fn dismiss_osd(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.osd = None;
        self.refresh(window, cx);
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Reading ShellState in render would subscribe this window to *every*
        // notification, including invisible cava frames and hardware samples.
        if self.column.is_some() {
            return self.refresh_column(window, cx);
        }
        self.sync_spectrum(cx);
        let colors = Colors::from(styles::palette(cx));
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
            cx,
        );
        let state = self.model.read(cx);
        let selected = state
            .media
            .as_ref()
            .map(|m| content::selected_service(m, self.selected_service.as_deref()));
        let selection_changed = selected != self.selected_service.as_deref();
        if selection_changed {
            self.selected_service = selected.map(str::to_owned);
        }
        let pill = notices::pill(&self.monitor, cx);
        let mut content = if let Some(notice) = pill.filter(|p| !p.overlay) {
            Content::Notification(notice)
        } else if let Some(face) = face.filter(|_| !separate) {
            Content::Osd(face)
        } else if let Some(view) = &self.launcher {
            Content::Search(view.clone().into(), self.launcher_wide)
        } else {
            Content::read(
                state,
                &self.monitor,
                self.tab,
                &self.config,
                self.hovered,
                self.tray_ui.read(cx).menu_open_on(window),
                self.spectrum.target || self.spectrum.amount(Instant::now()) > 0.,
            )
        };
        if let Content::Dashboard(_, data) = &mut content {
            data.inhibition = panel::inhibition(cx);
        }
        if let Some(circles) = &self.circles {
            circles.update(cx, |host, cx| {
                host.select_media(self.selected_media_service(), cx)
            });
        }
        // Pill and peek share the header buttons; the dashboard has its own tray.
        let remaining_buttons: &[_] = match (&self.content, &content) {
            (Content::Dashboard(..), Content::Dashboard(_, data)) => &data.tray,
            (Content::Pill(_) | Content::Peek(..), Content::Pill(h) | Content::Peek(h, _)) => {
                &h.tray
            }
            _ => &[],
        };
        if self
            .tray_ui
            .read(cx)
            .island_menu_retired(window, remaining_buttons)
        {
            self.tray_ui.update(cx, |ui, cx| ui.dismiss(cx));
        }
        let stage = content.stage();
        let from = self.content.stage();
        let changed = content != self.content || colors != self.colors;
        self.colors = colors;
        let old = std::mem::replace(&mut self.content, content);
        if from != stage
            && stage == Stage::Search
            && let Some(view) = &self.launcher
        {
            view.update(cx, |view, cx| view.attach_island(window, true, cx));
        }
        self.sync_clock(window, cx);
        self.sync_history_tick(self.content.shows_history(), cx);
        if from != stage {
            // Never mount a detached launcher in both windows. A reversal
            // before content-in starts keeps the face that's still visible.
            if self.sample.incoming > 0. || self.outgoing.is_none() {
                self.outgoing = (from != Stage::Search).then_some(old);
            } else {
                self.sample.incoming = self.sample.outgoing;
            }
        }
        let moved = self.retarget(from, window, cx);
        if !moved {
            self.sync_layers(window, cx);
        }
        if moved || changed || selection_changed {
            cx.notify();
        }
    }

    fn sync_history_tick(&mut self, visible: bool, cx: &mut Context<Self>) {
        if !visible {
            self.history_tick = None;
        } else if self.history_tick.is_none() {
            self.history_tick = Some(cx.spawn(async |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn sync_spectrum(&mut self, cx: &mut Context<Self>) {
        let active = circle_playing(self.model.read(cx), &self.config);
        let shell = &self.config.shell;
        let duration = Duration::from_millis(
            motion::auxiliary_duration_ms(
                shell.motion,
                !cx.reduce_motion(),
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
            let host = self.layer.window.clone();
            self.spectrum_hide = Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let _ = host.get().update(cx, |view, window, cx| {
                    view.spectrum.set(false, Instant::now(), duration);
                    view.refresh(window, cx);
                    cx.notify();
                });
                cx.background_executor().timer(duration).await;
                let _ = host.get().update(cx, |view, window, cx| {
                    view.spectrum_hide = None;
                    view.refresh(window, cx);
                });
            }));
        }
    }

    fn target(&self, cx: &App) -> Frame {
        let height = self
            .panel_height
            .filter(|(stage, _)| *stage == self.content.stage())
            .map(|(_, h)| h);
        self.layout.styled_target(&self.content, height, cx)
    }

    fn persistent_header(&self) -> bool {
        self.content.stage().persistent() && self.animation.as_ref().is_none_or(|(_, a, _)| a.roll)
    }

    fn decorative_motion(&self, cx: &App) -> bool {
        !cx.reduce_motion()
            && self
                .config
                .shell
                .motion
                .map_or(self.config.shell.animation_ms > 0, |m| {
                    m.duration_scale > 0.
                })
    }

    fn retarget(&mut self, from: Stage, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let stage = self.content.stage();
        let target = self.target(cx);
        if from == stage {
            if let Some((_, anim, _)) = &mut self.animation {
                if anim.target == target {
                    return false;
                }
                // Measuring newly mapped content must not restart the fade.
                if anim.target.width == target.width && stage.panel() {
                    anim.target = target;
                    self.apply_frame(true, window, cx);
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
            window.is_visible() && !cx.reduce_motion(),
        );
        if animation.duration.is_zero() {
            self.animation = None;
            self.outgoing = None;
            self.sample = Sample::settled(target, stage);
        } else {
            let duration = animation.duration;
            let host = self.layer.window.clone();
            let settle = cx.spawn(async move |_, cx| {
                cx.background_executor().timer(duration).await;
                let _ = host.get().update(cx, Self::finish_animation);
            });
            self.sample = animation.sample(Duration::ZERO);
            self.animation = Some((Instant::now(), animation, settle));
        }
        self.apply_frame(self.animation.is_some(), window, cx);
        true
    }

    fn finish_animation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, anim, _)) = self.animation.take() {
            self.sample = Sample::settled(anim.target, anim.stage);
            self.outgoing = None;
            self.apply_frame(true, window, cx);
            cx.notify();
        }
    }

    fn apply_frame(&mut self, animated: bool, window: &mut Window, cx: &mut Context<Self>) {
        // A region that shrinks past the pointer delivers no leave; drop hover ourselves.
        if self.hovered
            && !self.locked.get()
            && !self.tray_ui.read(cx).menu_open()
            && !self
                .input_region()
                .iter()
                .any(|r| r.contains(&window.mouse_position()))
        {
            self.hovered = false;
            self.refresh(window, cx);
        }
        if self.locked.get() {
            window.set_input_region(Some(&[]));
        } else if animated {
            window.set_input_region_for_next_frame(self.input_region());
        } else {
            window.set_input_region(Some(&self.input_region()));
        }
        self.sync_layers(window, cx);
    }

    fn input_region(&self) -> Vec<Bounds<Pixels>> {
        let stage = self.content.stage();
        self.layout.input(
            self.layout.feedback_frame(self.sample.frame, &self.content),
            self.size,
            stage.persistent(),
            stage == Stage::Peek,
        )
    }

    fn sync_clock(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !window.is_visible() || self.content.header().is_none() {
            self.clock_task = None;
        } else if self.clock_task.is_none() {
            (self.clock, self.date) = local_clock();
            self.clock_task = Some(cx.spawn_in(window, async |this, cx| {
                loop {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default();
                    let remaining = Duration::from_secs(60 - now.as_secs() % 60)
                        - Duration::from_nanos(u64::from(now.subsec_nanos()));
                    cx.background_executor().timer(remaining).await;
                    if this
                        .update_in(cx, |island, window, cx| {
                            if window.is_visible() && island.content.header().is_some() {
                                (island.clock, island.date) = local_clock();
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    fn header(&self, header: &Header, expanded: bool, cx: &Context<Self>) -> Stateful<Div> {
        const CONTENT: &str = "box.island-surface button.compact-pill box.compact-content";
        // The compact GTK row has a workspace box, a clock/date box, then
        // the battery label. Preserve that order in the semantic CSS paths.
        const CLOCK: &str = "box.island-surface button.compact-pill box.compact-content box+box";
        let colors = self.colors;
        let toggle = if expanded {
            "Close dashboard"
        } else {
            "Open dashboard"
        };
        let mut row = div()
            .id("island-header")
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .h_full()
            .flex_shrink_0()
            .px_3()
            .cursor_pointer()
            .map(|s| styles::apply(cx, CONTENT, s))
            .role(Role::Button)
            .aria_label(toggle)
            .aria_expanded(expanded)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.border_1().border_color(colors.primary))
            .on_click(cx.listener(|this, _, _, cx| {
                super::request_from_island(
                    IpcCommand::Toggle {
                        monitor: MonitorTarget::Named(this.monitor.clone()),
                    },
                    cx,
                );
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                        this.scroll_workspace(event.delta, cx);
                        cx.stop_propagation();
                    }))
                    .children(
                        header
                            .dots
                            .iter()
                            .map(|chip| self.workspace(chip, true, cx)),
                    ),
            );
        if header.playing {
            row = row.child(
                panel::row()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                        this.scroll_volume(event.delta, cx);
                        cx.stop_propagation();
                    }))
                    .when_some(header.app_icon.as_deref(), |s, name| {
                        s.child(icons::foreign(
                            Some(name),
                            Icon::Executable,
                            self.layout.scaled(16.),
                            colors.text,
                        ))
                    })
                    .when_some(header.levels, |s, levels| {
                        s.child(visuals::spectrum(levels, 1., colors, self.layout.scale))
                    })
                    .child(
                        div()
                            .truncate()
                            .min_w_0()
                            .flex_1()
                            .text_color(colors.text)
                            .child(header.caption.clone()),
                    )
                    .when(header.other_sources > 0, |s| {
                        s.child(
                            div()
                                .flex_none()
                                .text_color(colors.muted)
                                .child(format!("+{}", header.other_sources)),
                        )
                    }),
            );
        }
        row.child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .when(!header.caption.is_empty(), |s| s.flex_none())
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(colors.tertiary)
                        .font_weight(FontWeight::BOLD)
                        .map(|s| styles::apply(cx, &format!("{CLOCK} label.compact-clock"), s))
                        .child(self.clock.clone()),
                )
                .when_some(header.levels.filter(|_| !header.playing), |s, levels| {
                    s.child(visuals::spectrum(
                        levels,
                        self.spectrum.amount(Instant::now()),
                        colors,
                        self.layout.scale,
                    ))
                })
                .when(self.sample.date > 0., |s| {
                    s.child(
                        div()
                            .truncate()
                            .opacity(self.sample.date)
                            .text_color(colors.muted)
                            .map(|s| {
                                styles::apply(
                                    cx,
                                    &format!("{CLOCK} label.compact-clock+box.compact-date label"),
                                    s,
                                )
                            })
                            .child(self.date.clone()),
                    )
                }),
        )
        .when_some(header.battery.filter(|_| !header.playing), |s, percent| {
            s.child(
                div()
                    .flex_shrink_0()
                    .text_color(colors.muted)
                    .map(|s| {
                        styles::apply(cx, &format!("{CONTENT} box+box+label.compact-battery"), s)
                    })
                    .child(format!("{percent}%")),
            )
        })
        .when(!header.tray.is_empty(), |s| {
            s.child(
                div()
                    .relative()
                    .flex_none()
                    .child(
                        panel::row()
                            .id("header-tray")
                            .gap(self.layout.scaled(3.))
                            .max_w(self.layout.scaled(120.))
                            .overflow_x_scroll()
                            .track_scroll(&self.tray_scroll)
                            .flex_none()
                            .children(header.tray.iter().map(|item| {
                                TrayUi::button(
                                    &self.tray_ui,
                                    item,
                                    self.layout.scaled(14.4),
                                    colors.text,
                                    None,
                                )
                            })),
                    )
                    .child(TrayUi::scroll_indicator(
                        &self.tray_scroll,
                        self.layout.scale,
                        colors,
                    )),
            )
        })
    }

    fn icon_button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        icon: Icon,
    ) -> Stateful<Div> {
        self.icon_toggle(id, label, icon, false)
    }

    fn icon_toggle(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        icon: Icon,
        pressed: bool,
    ) -> Stateful<Div> {
        let label = label.into();
        let (bg, fg) = (self.colors.primary, self.colors.on_primary);
        control(id, label.clone(), self.colors)
            .when(pressed, |s| s.bg(bg).text_color(fg))
            .hover(|s| s.bg(self.colors.primary).text_color(self.colors.on_primary))
            .tooltip(tip(label.to_string(), self.colors))
            .child(icons::chrome(
                icon,
                self.config.icons.style,
                self.layout.scaled(16.),
                if pressed { fg } else { self.colors.text },
            ))
    }

    fn workspace(&self, chip: &Chip, dot: bool, cx: &App) -> impl IntoElement {
        let monitor = chip.monitor.clone();
        let feedback = self.monitor.clone();
        let id = chip.id;
        let colors = self.colors;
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
        let button = div()
            .id((if dot { "dot" } else { "workspace" }, id as u64))
            .role(Role::Button)
            .tooltip(tip(format!("Workspace {}", chip.name), colors))
            .aria_label(format!(
                "Workspace {}{}",
                chip.name,
                if chip.active { ", active" } else { "" }
            ))
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.bg(colors.raised))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .rounded_full()
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                switch_workspace(monitor.clone(), id, feedback.clone(), cx);
            });
        if dot {
            button
                .hover(move |s| s.bg(colors.raised))
                .px(rems(0.16))
                .h(rems(1.65))
                .child(
                    div()
                        .w(if chip.active { rems(1.19) } else { rems(0.44) })
                        .h(rems(0.44))
                        .rounded_full()
                        .map(|s| styles::apply(cx, &path, s)),
                )
                .into_any_element()
        } else {
            let button = button
                .min_w(rems(2.))
                .px_2()
                .h(rems(1.8))
                .max_w(rems(7.))
                .truncate()
                .child(chip.name.clone());
            styles::paint_hover(cx, &path, button, self.decorative_motion(cx)).into_any_element()
        }
    }
}

pub(super) fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    colors: Colors,
) -> Stateful<Div> {
    let label = label.into();
    control(id, label.clone(), colors)
        .hover(|s| s.bg(colors.primary).text_color(colors.on_primary))
        .child(label)
}

pub(super) fn control(
    id: impl Into<ElementId>,
    label: SharedString,
    colors: Colors,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .px_2()
        .py_1()
        .bg(colors.raised)
        .text_color(colors.text)
        .focus_visible(move |s| s.bg(colors.primary).text_color(colors.on_primary))
}

fn switch_workspace(dispatch_monitor: String, id: i64, feedback: String, cx: &mut App) {
    let Some(permit) = super::action_permit(cx) else {
        return;
    };
    let dispatch_permit = permit.clone();
    let switched = cx.background_executor().spawn(async move {
        hyprland::switch_workspace_if(&dispatch_monitor, id, &|| dispatch_permit.is_current())
    });
    // Keep the dashboard's focus role through the compositor dispatch.
    cx.spawn(async move |cx| match switched.await {
        Ok(()) if permit.is_current() => {
            cx.update(|cx| super::workspace_feedback(feedback, id, permit, cx))
        }
        Err(error) => log::warn!("workspace switch failed: {error:#}"),
        Ok(()) => {}
    })
    .detach();
}

fn circle_playing(state: &ShellState, config: &AppConfig) -> bool {
    config.media.visualizer
        && config.circles.contains(crate::config::CircleModule::Media)
        && state
            .media
            .as_ref()
            .is_some_and(|m| m.status == crate::state::PlaybackStatus::Playing)
}

struct Tip(String, Colors);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .px_2()
            .py_1()
            .bg(self.1.raised)
            .text_color(self.1.text)
            .text_size(rems(0.75))
            .child(self.0.clone())
    }
}

pub(in crate::gpui_shell) fn tip(
    label: impl Into<String>,
    colors: Colors,
) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let text = label.into();
    move |_, cx| cx.new(|_| Tip(text.clone(), colors)).into()
}

fn meter(fraction: f32, colors: Colors, cx: &App, path: &str, fill: &str) -> Div {
    let trough = format!("{path} trough");
    div()
        .w_full()
        .h(rems(0.32))
        .rounded_full()
        .bg(colors.raised)
        .map(|s| styles::apply(cx, &trough, s))
        .child(
            div()
                .w(relative(fraction.clamp(0., 1.)))
                .h_full()
                .rounded_full()
                .bg(colors.primary)
                .map(|s| styles::apply(cx, &format!("{trough} {fill}"), s)),
        )
}

pub(super) fn run(
    cx: &App,
    action: impl FnOnce(&crate::tarragon::ActionPermit) -> Result<()> + Send + 'static,
) {
    if let Some(permit) = super::action_permit(cx) {
        run_permitted(cx, permit, action);
    }
}

pub(super) fn run_permitted(
    cx: &App,
    permit: crate::tarragon::ActionPermit,
    action: impl FnOnce(&crate::tarragon::ActionPermit) -> Result<()> + Send + 'static,
) {
    cx.background_executor()
        .spawn(dispatch_action(permit, action))
        .detach();
}

async fn dispatch_action(
    permit: crate::tarragon::ActionPermit,
    action: impl FnOnce(&crate::tarragon::ActionPermit) -> Result<()>,
) {
    if permit.is_current()
        && let Err(error) = action(&permit)
    {
        log::warn!("island action failed: {error:#}");
    }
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

    #[tokio::test]
    async fn queued_island_action_cannot_dispatch_during_lock_or_after_release() {
        let gate = std::sync::Arc::new(crate::tarragon::ActionGate::default());
        let calls = std::cell::RefCell::new(Vec::new());
        let queue = |name| {
            let calls = &calls;
            dispatch_action(gate.permit(), move |_| {
                calls.borrow_mut().push(name);
                Ok(())
            })
        };
        let already_started = queue("already started");
        let while_locked = queue("queued before lock, drained while locked");
        let after_release = queue("queued before lock, drained after release");
        already_started.await;
        gate.set_locked(true);
        while_locked.await;
        gate.set_locked(false);
        after_release.await;
        queue("fresh").await;
        assert_eq!(*calls.borrow(), ["already started", "fresh"]);
    }

    #[test]
    fn standalone_launcher_and_desktop_inset_use_target_scale() {
        let mut config = AppConfig::default();
        config.shell.scale = 1.;
        config.shell.monitor_scales.insert("DP-2".into(), 1.5);
        let output = size(px(1920.), px(1080.));
        assert_eq!(launcher_origin(&config, "DP-1", output).0, px(16.));
        assert_eq!(launcher_origin(&config, "DP-2", output).0, px(24.));
        assert_eq!(desktop_top_inset(&config, "DP-2", output), px(81.));
    }

    #[test]
    fn expanded_width_matches_gtk_at_auto_and_explicit_scales() {
        let page = Content::Weather(Header::default(), None, false);
        let mut config = AppConfig::default();
        let output = size(px(3840.), px(2160.));
        assert_eq!(
            Layout::new(&config, "DP-1", output)
                .target(&page, None)
                .width,
            px(704.)
        );

        config.shell.scale = 2.;
        assert_eq!(
            Layout::new(&config, "DP-1", output)
                .target(&page, None)
                .width,
            px(866.)
        );
        let narrow = size(px(640.), px(480.));
        assert_eq!(
            Layout::new(&config, "DP-1", narrow)
                .target(&page, None)
                .width,
            narrow.width
        );
    }

    #[test]
    fn compact_input_does_not_cover_corners_or_the_closed_dashboard() {
        let layout = Layout::new(&AppConfig::default(), "DP-1", size(px(1920.), px(1080.)));
        let frame = Frame {
            width: px(224.),
            height: px(32.),
            y: px(0.),
            header: px(32.),
            radius: px(16.),
            panel_top_radius: px(0.),
            panel_bottom_radius: px(30.),
        };
        let region = layout.input(frame, frame.extent(), true, false);
        let accepts = |x, y| {
            region
                .iter()
                .any(|r| r.contains(&point(px(x), px(y) + layout.shadow_headroom())))
        };
        assert!(accepts(1., 16.) && accepts(112., 1.) && accepts(112., 31.));
        assert!(!accepts(0., 0.) && !accepts(223., 31.) && !accepts(112., 60.));
    }

    #[test]
    fn peek_unrolls_behind_the_header_and_leaves_its_shoulders_click_through() {
        let mut config = AppConfig::default();
        config.shell.motion = Some(crate::config::MotionConfig::default());
        let layout = Layout::new(&config, "DP-1", size(px(1024.), px(220.)));
        let peek = Content::Peek(Header::default(), Default::default());
        let frame = layout.target(&peek, Some(px(270.)));
        assert_eq!(frame.width, px(500.));
        assert_eq!(frame.y, px(6.));
        assert!(frame.extent().height + layout.top < layout.output.height);
        let region = layout.input(frame, frame.extent(), true, true);
        let accepts = |x, y| {
            region
                .iter()
                .any(|r| r.contains(&point(px(x), px(y) + layout.shadow_headroom())))
        };
        assert!(accepts(250., 0.) && accepts(5., 20.) && accepts(250., 100.));
        assert!(!accepts(5., 100.) && !accepts(499., 70.));
    }
}
