//! The lock screen surface.
//!
//! A real compositor-enforced lock through `gtk4-session-lock`, the
//! sibling crate to `gtk4-layer-shell` wrapping the same C library and
//! speaking `ext-session-lock-v1`. The protocol blanks every other surface
//! (including the island) while locked, and keeps the session locked if
//! this process dies -- crash-safety is the compositor's job, not ours.
//! See <https://wayland.app/protocols/ext-session-lock-v1>.
//!
//! One card-bearing window per output on an opaque black background,
//! reusing the island's surface styles and `@ms_*` palette roles.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use gtk::{
    Align, Application, ApplicationWindow, Orientation, Overflow,
    gdk::{self, prelude::*},
    glib::{self, translate::ToGlibPtr},
    prelude::*,
};
use gtk4_session_lock::Instance as SessionLockInstance;
use log::{debug, info, warn};
use zeroize::Zeroizing;

use super::format::format_uptime;
use super::icon::Icon;
use super::{automatic_scale, resolved_scale, scale_class, scaled};
use crate::{
    config::IconStyle,
    lock::{AuthAnswer, AuthPrompt, AuthReply, AuthRequest, Outcome},
    state::{SystemInfoState, SystemSnapshot, WeatherState},
    system::PowerAction,
};

const CARD_WIDTH: i32 = 430;
/// Design-time gap between the card's rows.
const CARD_SPACING: i32 = 12;
const INITIAL_PROMPT: &str = "Password or TOTP; Enter for YubiKey";

/// Queues a new attempt. Subsequent answers go directly to its conversation.
pub type LockSubmitAction = Rc<dyn Fn(AuthRequest) -> bool>;
/// Invoked once the [`LockSession`] is no longer authoritative -- either the
/// compositor refused the lock, or the session has been unlocked. The
/// receiver should drop its `Rc<LockSession>`.
pub type LockEndedAction = Rc<dyn Fn(&LockSession, bool)>;
/// Runs a logind power request away from the GTK thread and reports its result.
pub type LockPowerAction = Rc<dyn Fn(PowerAction, async_channel::Sender<Result<(), String>>)>;
/// Reports actual compositor lock acquisition/release for logind metadata.
pub type LockStateAction = Rc<dyn Fn(bool)>;

pub struct LockActions {
    pub submit: LockSubmitAction,
    pub power: LockPowerAction,
    pub ended: LockEndedAction,
    pub state_changed: LockStateAction,
}

#[derive(Clone, Copy)]
pub struct LockAnimation {
    pub enabled: bool,
    pub duration_ms: u32,
}

impl LockAnimation {
    fn duration(self) -> Option<u32> {
        (self.enabled && self.duration_ms > 0).then_some(self.duration_ms)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockIntent {
    Hold,
    Exit { ticket: u64, ready: bool },
    Ending { relock: bool },
}

impl LockIntent {
    fn accepts_auth(self, current: u64, busy: bool, incoming: u64) -> bool {
        self == Self::Hold && crate::lock::auth_event_is_current(current, busy, incoming)
    }

    fn request_lock(&mut self) {
        *self = match *self {
            Self::Ending { .. } => Self::Ending { relock: true },
            _ => Self::Hold,
        };
    }

    fn request_unlock(&mut self, ticket: u64) -> bool {
        match self {
            Self::Hold => {
                *self = Self::Exit {
                    ticket,
                    ready: false,
                };
                true
            }
            Self::Ending { relock } => {
                *relock = false;
                false
            }
            Self::Exit { .. } => false,
        }
    }

    fn finish_exit(&mut self, ticket: u64, acquired: bool) -> bool {
        match self {
            Self::Exit {
                ticket: active,
                ready,
            } if *active == ticket => {
                *ready = true;
                if acquired {
                    *self = Self::Ending { relock: false };
                }
                acquired
            }
            _ => false,
        }
    }
}

/// One output's lock surface. Built fresh for every `monitor` signal and
/// destroyed by the library itself when the output disappears or the lock
/// ends -- this struct only holds the widget handles needed to update it.
struct LockWindow {
    window: glib::WeakRef<ApplicationWindow>,
    content: glib::WeakRef<gtk::Box>,
    entry: glib::WeakRef<gtk::PasswordEntry>,
    prompt: glib::WeakRef<gtk::Label>,
    status: glib::WeakRef<gtk::Label>,
    clock: glib::WeakRef<gtk::Label>,
    date: glib::WeakRef<gtk::Label>,
    caps: glib::WeakRef<gtk::Label>,
    system_info: glib::WeakRef<gtk::Label>,
    battery: glib::WeakRef<gtk::Label>,
    weather: glib::WeakRef<gtk::Label>,
    power_buttons: Vec<(PowerAction, glib::WeakRef<gtk::Button>)>,
    content_animation: Rc<Cell<u64>>,
}

impl LockWindow {
    /// `assign_window_to_monitor` gives this surface its role; `present()`
    /// is an error per the library's docs.
    fn new(
        application: &Application,
        scale: f64,
        system: &SystemSnapshot,
        weather_state: Option<&WeatherState>,
        animation: LockAnimation,
        icons: IconStyle,
    ) -> (Self, ApplicationWindow) {
        let window = ApplicationWindow::builder()
            .application(application)
            .title("mithshell lock")
            .decorated(false)
            .build();
        window.add_css_class("mithshell-lock");
        if let Some(class) = scale_class(scale) {
            window.add_css_class(class);
        }

        let card = gtk::Box::new(Orientation::Vertical, scaled(CARD_SPACING, scale));
        card.add_css_class("island-surface");
        card.add_css_class("lock-card");
        card.set_overflow(Overflow::Hidden);
        card.set_halign(Align::Center);
        card.set_valign(Align::Center);
        card.set_size_request(scaled(CARD_WIDTH, scale), -1);
        if animation.duration().is_some() {
            card.set_opacity(0.0);
        }

        let eyebrow = gtk::Label::new(Some("LOCKED"));
        eyebrow.add_css_class("eyebrow");
        eyebrow.set_halign(Align::Center);

        let clock = gtk::Label::new(None);
        clock.add_css_class("hero-time");
        clock.set_halign(Align::Center);

        let date = gtk::Label::new(None);
        date.add_css_class("hero-date");
        date.set_halign(Align::Center);
        let (time_text, date_text) = clock_text();
        clock.set_label(&time_text);
        date.set_label(&date_text);

        let user = gtk::Label::new(Some(crate::lock::user_label()));
        user.add_css_class("lock-user");
        user.set_halign(Align::Center);
        user.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let system_info = gtk::Label::new(None);
        system_info.add_css_class("lock-system-info");
        system_info.set_halign(Align::Center);
        system_info.set_ellipsize(gtk::pango::EllipsizeMode::End);
        system_info.set_max_width_chars(48);

        let context = gtk::Box::new(Orientation::Horizontal, scaled(8, scale));
        context.add_css_class("lock-context");
        context.set_halign(Align::Center);
        let battery = gtk::Label::new(None);
        battery.add_css_class("lock-info-chip");
        battery.set_ellipsize(gtk::pango::EllipsizeMode::End);
        battery.set_max_width_chars(20);
        let weather = gtk::Label::new(None);
        weather.add_css_class("lock-info-chip");
        weather.set_ellipsize(gtk::pango::EllipsizeMode::End);
        weather.set_max_width_chars(28);
        context.append(&battery);
        context.append(&weather);

        let entry = gtk::PasswordEntry::new();
        entry.add_css_class("lock-entry");
        entry.set_show_peek_icon(true);
        entry.set_activates_default(false);
        entry.set_placeholder_text(Some(INITIAL_PROMPT));
        entry.set_hexpand(true);

        let prompt = gtk::Label::new(None);
        prompt.add_css_class("lock-status");
        prompt.set_wrap(true);
        prompt.set_justify(gtk::Justification::Center);
        prompt.set_mnemonic_widget(Some(&entry));
        prompt.set_visible(false);

        let caps = gtk::Label::new(Some("CAPS LOCK"));
        caps.add_css_class("lock-caps");
        caps.set_halign(Align::Center);
        caps.set_visible(false);

        let status = gtk::Label::new(None);
        status.add_css_class("lock-status");
        status.set_halign(Align::Center);
        status.set_wrap(true);
        status.set_justify(gtk::Justification::Center);
        // Reserve the row so a message appearing does not resize the card.
        status.set_size_request(-1, scaled(18, scale));

        let power_row = gtk::Box::new(Orientation::Horizontal, scaled(8, scale));
        power_row.add_css_class("lock-power-row");
        power_row.set_homogeneous(true);
        let power_specs = [
            (PowerAction::PowerOff, Icon::Shutdown, "Power off"),
            (PowerAction::Suspend, Icon::Suspend, "Suspend"),
            (PowerAction::Reboot, Icon::Reboot, "Reboot"),
        ];
        let mut power_buttons = Vec::with_capacity(power_specs.len());
        for (action, icon, label) in power_specs {
            let button = power_button(icon, label, icons);
            if matches!(action, PowerAction::PowerOff | PowerAction::Reboot) {
                button.add_css_class("danger");
            }
            power_row.append(&button);
            power_buttons.push((action, button.downgrade()));
        }

        for child in [
            eyebrow.upcast_ref::<gtk::Widget>(),
            clock.upcast_ref(),
            date.upcast_ref(),
            user.upcast_ref(),
            system_info.upcast_ref(),
            context.upcast_ref(),
            prompt.upcast_ref(),
            entry.upcast_ref(),
            caps.upcast_ref(),
            status.upcast_ref(),
            power_row.upcast_ref(),
        ] {
            card.append(child);
        }
        window.set_child(Some(&card));

        let lock_window = Self {
            window: window.downgrade(),
            content: card.downgrade(),
            entry: entry.downgrade(),
            prompt: prompt.downgrade(),
            status: status.downgrade(),
            clock: clock.downgrade(),
            date: date.downgrade(),
            caps: caps.downgrade(),
            system_info: system_info.downgrade(),
            battery: battery.downgrade(),
            weather: weather.downgrade(),
            power_buttons,
            content_animation: Rc::new(Cell::new(0)),
        };
        lock_window.update_system(system);
        lock_window.update_weather(weather_state);
        (lock_window, window)
    }

    fn fade_in(&self, animation: LockAnimation) {
        let Some(content) = self.content.upgrade() else {
            return;
        };
        if let Some(duration_ms) = animation.duration() {
            animate_opacity(
                content.upcast_ref(),
                1.0,
                duration_ms,
                &self.content_animation,
            );
        } else {
            content.set_opacity(1.0);
        }
    }

    fn fade_out(&self, duration_ms: u32) {
        if let Some(content) = self.content.upgrade() {
            content.set_sensitive(false);
            animate_opacity(
                content.upcast_ref(),
                0.0,
                duration_ms,
                &self.content_animation,
            );
        }
    }

    fn set_auth_input(&self, enabled: bool, prompt: Option<&AuthPrompt>) {
        if let Some(entry) = self.entry.upgrade() {
            entry.set_show_peek_icon(prompt.is_none());
            // GtkPasswordEntry delegates its editable to GtkText.
            if let Some(text) = entry.delegate().and_downcast::<gtk::Text>() {
                text.set_visibility(prompt.is_some_and(|prompt| prompt.echo));
            }
            entry.set_placeholder_text(Some(if prompt.is_some() {
                "Answer"
            } else {
                INITIAL_PROMPT
            }));
            entry.set_sensitive(enabled);
        }
        if let Some(label) = self.prompt.upgrade() {
            label.set_label(prompt.map_or("", |prompt| {
                if prompt.message.is_empty() {
                    "Additional authentication required"
                } else {
                    &prompt.message
                }
            }));
            label.set_visible(prompt.is_some());
        }
    }

    fn set_status(&self, message: &str, error: bool) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        status.set_label(message);
        if error {
            status.add_css_class("error");
        } else {
            status.remove_css_class("error");
        }
    }

    fn update_system(&self, snapshot: &SystemSnapshot) {
        if let Some(label) = self.system_info.upgrade() {
            label.set_label(
                &snapshot
                    .info
                    .as_ref()
                    .map(system_info_text)
                    .unwrap_or_default(),
            );
            label.set_visible(snapshot.info.is_some());
        }
        if let Some(label) = self.battery.upgrade() {
            if let Some(battery) = &snapshot.battery {
                label.set_label(&format!("BAT {}% · {}", battery.percent, battery.status));
                label.set_visible(true);
            } else {
                label.set_visible(false);
            }
        }
    }

    fn update_weather(&self, state: Option<&WeatherState>) {
        let Some(label) = self.weather.upgrade() else {
            return;
        };
        if let Some(state) = state {
            label.set_label(&format!(
                "{}°C · {} · {}",
                state.current_c, state.description, state.location
            ));
            label.set_visible(true);
        } else {
            label.set_visible(false);
        }
    }

    fn set_power_sensitive(&self, sensitive: bool) {
        for (_, button) in &self.power_buttons {
            if let Some(button) = button.upgrade() {
                button.set_sensitive(sensitive);
            }
        }
    }
}

/// A live lock. Dropping it does not unlock the session -- only a
/// successful PAM attempt ([`resolve`][Self::resolve] with
/// [`Outcome::Granted`]) or [`force_unlock`][Self::force_unlock] does, both
/// of which go through [`gtk4_session_lock::Instance::unlock`]. This is
/// deliberate: it is what makes the lock survive this process crashing.
pub struct LockSession {
    instance: SessionLockInstance,
    windows: RefCell<HashMap<String, Rc<LockWindow>>>,
    application: Application,
    scale: f64,
    animation: LockAnimation,
    /// How the power-row icons are drawn; see [`crate::ui::icon`].
    icons: IconStyle,
    initial_system: RefCell<SystemSnapshot>,
    initial_weather: RefCell<Option<WeatherState>>,
    submit: LockSubmitAction,
    power: LockPowerAction,
    on_ended: LockEndedAction,
    state_changed: LockStateAction,
    auth: RefCell<Option<AuthAttempt>>,
    auth_retired: Cell<bool>,
    power_pending: Cell<bool>,
    attempts: Cell<u32>,
    intent: Cell<LockIntent>,
    exit_ticket: Cell<u64>,
    exit_source: RefCell<Option<glib::SourceId>>,
    clock_source: RefCell<Option<glib::SourceId>>,
    caps_handler: RefCell<Option<(gdk::Device, glib::SignalHandlerId)>>,
}

struct AuthAttempt {
    generation: u64,
    answers: AuthReply,
    prompt: Option<AuthPrompt>,
}

impl LockSession {
    /// Prepares a session. The caller publishes it before calling `start`.
    pub fn new(
        application: &Application,
        configured_scale: f64,
        system: &SystemSnapshot,
        weather: Option<&WeatherState>,
        animation: LockAnimation,
        icons: IconStyle,
        actions: LockActions,
    ) -> Rc<Self> {
        let session = Rc::new(Self {
            instance: SessionLockInstance::new(),
            windows: RefCell::new(HashMap::new()),
            application: application.clone(),
            scale: configured_scale,
            animation,
            icons,
            initial_system: RefCell::new(system.clone()),
            initial_weather: RefCell::new(weather.cloned()),
            submit: actions.submit,
            power: actions.power,
            on_ended: actions.ended,
            state_changed: actions.state_changed,
            auth: RefCell::new(None),
            auth_retired: Cell::new(false),
            power_pending: Cell::new(false),
            attempts: Cell::new(0),
            intent: Cell::new(LockIntent::Hold),
            exit_ticket: Cell::new(0),
            exit_source: RefCell::new(None),
            clock_source: RefCell::new(None),
            caps_handler: RefCell::new(None),
        });

        let weak = Rc::downgrade(&session);
        session.instance.connect_failed(move |_| {
            warn!(
                "the compositor refused to lock the session (another lock holder, or ext-session-lock-v1 is unsupported)"
            );
            if let Some(session) = weak.upgrade() {
                session.end();
            }
        });

        let weak = Rc::downgrade(&session);
        session.instance.connect_locked(move |_| {
            info!("session locked");
            if let Some(session) = weak.upgrade() {
                (session.state_changed)(true);
                session.focus_active_entry();
                if let LockIntent::Exit {
                    ticket,
                    ready: true,
                } = session.intent.get()
                {
                    // Finish outside the native acquisition callback.
                    let weak = Rc::downgrade(&session);
                    glib::idle_add_local_once(move || {
                        if let Some(session) = weak.upgrade() {
                            session.finish_exit(ticket);
                        }
                    });
                }
            }
        });

        let weak = Rc::downgrade(&session);
        session.instance.connect_unlocked(move |_| {
            info!("session unlocked");
            if let Some(session) = weak.upgrade() {
                (session.state_changed)(false);
                session.end();
            }
        });

        let weak = Rc::downgrade(&session);
        session.instance.connect_monitor(move |instance, monitor| {
            if let Some(session) = weak.upgrade() {
                session.add_monitor(instance, monitor);
            }
        });

        session
    }

    pub fn start(self: &Rc<Self>) -> bool {
        let requested = self.instance.lock();
        if matches!(self.intent.get(), LockIntent::Ending { .. }) {
            return false;
        }
        if !requested {
            self.end();
            return false;
        }
        self.start_clock();
        self.watch_caps_lock();
        true
    }

    pub fn is_acquired(&self) -> bool {
        self.instance.is_locked()
    }

    /// Cancels any uncommitted exit. Once native teardown starts, record a
    /// fresh lock request to run after the library finishes releasing.
    pub fn request_lock(&self) -> bool {
        let previous = self.intent.get();
        let mut intent = previous;
        intent.request_lock();
        self.intent.set(intent);
        if matches!(previous, LockIntent::Ending { .. }) {
            return true;
        }
        if previous == LockIntent::Hold && self.auth.borrow().is_none() {
            return false;
        }
        self.cancel_exit_timer();
        self.reset_auth_ui();
        for window in self.windows.borrow().values() {
            if let Some(content) = window.content.upgrade() {
                content.set_sensitive(true);
            }
            window.fade_in(self.animation);
        }
        self.focus_active_entry();
        true
    }

    /// Builds and immediately assigns a lock surface for one output.
    fn add_monitor(self: &Rc<Self>, instance: &SessionLockInstance, monitor: &gdk::Monitor) {
        if matches!(self.intent.get(), LockIntent::Ending { .. }) {
            return;
        }
        let Some(connector) = monitor.connector().map(|value| value.to_string()) else {
            warn!("ignoring a monitor without a connector name");
            return;
        };
        if self.windows.borrow().contains_key(&connector) {
            // The library documents one `monitor` signal per output; stay
            // idempotent rather than trust that absolutely.
            return;
        }

        let scale = resolved_scale(self.scale, automatic_scale(monitor));
        let system = self.initial_system.borrow();
        let weather = self.initial_weather.borrow();
        let (window, gtk_window) = LockWindow::new(
            &self.application,
            scale,
            &system,
            weather.as_ref(),
            self.animation,
            self.icons,
        );
        drop(weather);
        drop(system);
        let window = Rc::new(window);
        self.connect_window(&window);

        // gtk-session-lock destroys the assigned window when its monitor is
        // invalidated. Detach it first: GTK 4.22.4 otherwise reaches
        // gdk_wayland_toplevel_remove_from_session with a null toplevel
        // (GNOME/gtk#8098). Keep it alive through the library's after-handler,
        // but remove the stale connector immediately so a replacement monitor
        // can rebuild its surface during the same main-loop turn.
        let weak_session = Rc::downgrade(self);
        let weak_window = gtk_window.downgrade();
        let invalidated_connector = connector.clone();
        monitor.connect_invalidate(move |_| {
            let retained_window = weak_window.upgrade();
            if let Some(window) = retained_window.as_ref() {
                window.set_application(None::<&Application>);
            }
            if let Some(session) = weak_session.upgrade() {
                session.windows.borrow_mut().remove(&invalidated_connector);
            }
            glib::idle_add_local_once(move || drop(retained_window));
        });

        // `assign_window_to_monitor` may round-trip Wayland, so publish the
        // entry first; an output disappearing during that round-trip must not
        // be reinserted after the invalidation handler removes it.
        self.windows.borrow_mut().insert(connector, window.clone());
        instance.assign_window_to_monitor(&gtk_window, monitor);
        if let Some(entry) = window.entry.upgrade() {
            entry.grab_focus();
        }
        if self.intent.get() == LockIntent::Hold {
            window.fade_in(self.animation);
        } else if let Some(duration_ms) = self.animation.duration() {
            window.fade_out(duration_ms);
        }
    }

    fn connect_window(self: &Rc<Self>, window: &Rc<LockWindow>) {
        let Some(entry) = window.entry.upgrade() else {
            return;
        };
        let Some(gtk_window) = window.window.upgrade() else {
            return;
        };

        // Keep all outputs on the same GTK password buffer; mirroring
        // changed signals would make extra copies of each answer.
        let existing_entry = self
            .windows
            .borrow()
            .values()
            .find_map(|window| window.entry.upgrade());
        if let Some(existing_text) = existing_entry
            .and_then(|entry| entry.delegate())
            .and_downcast::<gtk::Text>()
            && let Some(text) = entry.delegate().and_downcast::<gtk::Text>()
        {
            text.set_buffer(&existing_text.buffer());
        }
        self.configure_auth_input(window);

        let weak = Rc::downgrade(self);
        entry.connect_activate(move |entry| {
            if let Some(session) = weak.upgrade() {
                session.submit(entry);
            }
        });

        for (action, button) in &window.power_buttons {
            let Some(button) = button.upgrade() else {
                continue;
            };
            let action = *action;
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(session) = weak.upgrade() {
                    session.request_power(action);
                }
            });
        }

        // Escape clears the buffer instead of dismissing anything.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            if let Some(session) = weak.upgrade() {
                session.clear();
            }
            glib::Propagation::Stop
        });
        gtk_window.add_controller(keys);

        // The compositor decides which lock surface has keyboard focus and
        // may move it as the pointer crosses outputs; make sure it always
        // lands on the entry rather than on the card.
        gtk_window.connect_is_active_notify(move |window| {
            if window.is_active() {
                entry.grab_focus();
            }
        });
    }

    fn clear(&self) {
        for window in self.windows.borrow().values() {
            if let Some(entry) = window.entry.upgrade() {
                entry.set_text("");
            }
        }
    }

    fn configure_auth_input(&self, window: &LockWindow) {
        let auth = self.auth.borrow();
        let prompt = auth.as_ref().and_then(|active| active.prompt.as_ref());
        let enabled = !self.auth_retired.get()
            && self.intent.get() == LockIntent::Hold
            && (auth.is_none() || prompt.is_some());
        window.set_auth_input(enabled, prompt);
    }

    fn refresh_auth_input(&self) {
        for window in self.windows.borrow().values() {
            self.configure_auth_input(window);
        }
    }

    fn submit(self: &Rc<Self>, entry: &gtk::PasswordEntry) {
        if self.auth_retired.get() || self.intent.get() != LockIntent::Hold || !self.is_acquired() {
            return;
        }
        self.submit_acquired(entry);
    }

    fn submit_acquired(self: &Rc<Self>, entry: &gtk::PasswordEntry) {
        let mut auth = self.auth.borrow_mut();
        if let Some(active) = auth.as_mut() {
            if active.prompt.take().is_none() {
                return;
            }
            let _ = active.answers.try_send(copy_auth_answer(entry));
            drop(auth);
            self.clear();
            self.refresh_auth_input();
            self.broadcast_status("Authenticating…", false);
            return;
        }
        let generation = crate::lock::next_auth_generation();
        let answer = copy_auth_answer(entry);
        let status = if answer.is_empty() {
            "Checking YubiKey…"
        } else {
            "Authenticating…"
        };
        let (request, answers) = AuthRequest::new(generation, answer);
        *auth = Some(AuthAttempt {
            generation,
            answers,
            prompt: None,
        });
        drop(auth);
        self.clear();
        self.refresh_auth_input();
        self.broadcast_status(status, false);
        if !(self.submit)(request) {
            self.resolve(
                generation,
                &Outcome::Failed("the authentication worker is gone".to_owned()),
            );
        }
    }

    fn auth_is_current(&self, generation: u64) -> bool {
        !self.auth_retired.get()
            && self.auth.borrow().as_ref().is_some_and(|active| {
                self.intent
                    .get()
                    .accepts_auth(active.generation, true, generation)
            })
    }

    pub fn prompt(&self, generation: u64, prompt: AuthPrompt) {
        if !self.auth_is_current(generation) {
            return;
        }
        let mut auth = self.auth.borrow_mut();
        if let Some(active) = auth.as_mut()
            && active.prompt.is_none()
        {
            active.prompt = Some(prompt);
            drop(auth);
            self.refresh_auth_input();
            self.focus_active_entry();
        }
    }

    /// Applies a live progress message from the PAM worker (for example
    /// `pam_u2f`'s "Please touch the device"). Ignored if it belongs to an
    /// attempt the user has already abandoned.
    pub fn progress(&self, generation: u64, message: &str) {
        if !self.auth_is_current(generation) || message.is_empty() {
            return;
        }
        self.broadcast_status(message, false);
    }

    /// Applies a final verdict from the PAM worker. On [`Outcome::Granted`]
    /// this starts the exit transition and then calls
    /// [`Instance::unlock`][gtk4_session_lock::Instance::unlock], which is
    /// what actually ends the compositor-enforced lock.
    pub fn resolve(self: &Rc<Self>, generation: u64, outcome: &Outcome) {
        if !self.auth_is_current(generation) {
            debug!("ignoring a stale authentication result");
            return;
        }
        let message = match outcome {
            Outcome::Granted => {
                self.begin_unlock();
                return;
            }
            Outcome::Denied(message) => {
                let attempts = self.attempts.get().saturating_add(1);
                self.attempts.set(attempts);
                if attempts > 1 {
                    format!("{message} ({attempts} failed attempts)")
                } else {
                    message.clone()
                }
            }
            Outcome::Failed(message) => {
                warn!("lock screen authentication failed: {message}");
                "Authentication unavailable; try again or use session recovery".to_owned()
            }
        };
        self.reset_auth_ui();
        self.broadcast_status(&message, true);
        self.focus_active_entry();
    }

    /// Retires this session's authentication before dropping/replacing it.
    /// Dropping the attempt releases PAM prompt waits, wipes unclaimed
    /// answers, and invalidates queued events for this generation.
    pub(crate) fn cancel_auth(&self) {
        if !self.auth_retired.replace(true) {
            self.reset_auth_ui();
        }
    }

    fn reset_auth_ui(&self) {
        self.auth.borrow_mut().take();
        self.clear();
        self.refresh_auth_input();
        self.broadcast_status("", false);
    }

    /// Unlocks without authenticating. `mithshell unlock` is a same-user,
    /// same-machine escape hatch: the IPC socket is restricted to this user
    /// by filesystem permissions and a peer-credential check.
    pub fn force_unlock(self: &Rc<Self>) {
        self.begin_unlock();
    }

    pub fn update_system(&self, snapshot: &SystemSnapshot) {
        *self.initial_system.borrow_mut() = snapshot.clone();
        for window in self.windows.borrow().values() {
            window.update_system(snapshot);
        }
    }

    pub fn update_weather(&self, state: &WeatherState) {
        *self.initial_weather.borrow_mut() = Some(state.clone());
        for window in self.windows.borrow().values() {
            window.update_weather(Some(state));
        }
    }

    fn request_power(self: &Rc<Self>, action: PowerAction) {
        if self.intent.get() != LockIntent::Hold || self.power_pending.replace(true) {
            return;
        }
        self.set_power_sensitive(false);
        self.broadcast_status(power_pending_message(action), false);

        let (sender, receiver) = async_channel::bounded(1);
        (self.power)(action, sender);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = receiver
                .recv()
                .await
                .unwrap_or_else(|_| Err("the power worker stopped unexpectedly".to_owned()));
            if let Some(session) = weak.upgrade() {
                session.resolve_power(action, result);
            }
        });
    }

    fn resolve_power(self: &Rc<Self>, action: PowerAction, result: Result<(), String>) {
        match result {
            Ok(()) if action == PowerAction::Suspend => {
                self.broadcast_status("Suspend requested", false);
                let weak = Rc::downgrade(self);
                glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
                    if let Some(session) = weak.upgrade() {
                        session.power_pending.set(false);
                        session.set_power_sensitive(true);
                        session.broadcast_status("", false);
                    }
                });
            }
            Ok(()) => self.broadcast_status(power_pending_message(action), false),
            Err(message) => {
                warn!("{} request failed: {message}", power_action_name(action));
                self.power_pending.set(false);
                self.set_power_sensitive(true);
                self.broadcast_status(
                    &format!("Could not {}: {message}", power_action_name(action)),
                    true,
                );
            }
        }
    }

    fn set_power_sensitive(&self, sensitive: bool) {
        for window in self.windows.borrow().values() {
            window.set_power_sensitive(sensitive);
        }
    }

    fn begin_unlock(self: &Rc<Self>) {
        let ticket = self.exit_ticket.get().wrapping_add(1);
        let mut intent = self.intent.get();
        let started = intent.request_unlock(ticket);
        self.intent.set(intent);
        if !started {
            return;
        }
        self.exit_ticket.set(ticket);
        self.reset_auth_ui();
        let Some(duration_ms) = self.animation.duration() else {
            self.finish_exit(ticket);
            return;
        };
        for window in self.windows.borrow().values() {
            window.fade_out(duration_ms);
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(
            std::time::Duration::from_millis(u64::from(duration_ms)),
            move || {
                if let Some(session) = weak.upgrade() {
                    session.exit_source.borrow_mut().take();
                    session.finish_exit(ticket);
                }
            },
        );
        *self.exit_source.borrow_mut() = Some(source);
    }

    fn cancel_exit_timer(&self) {
        if let Some(source) = self.exit_source.borrow_mut().take() {
            source.remove();
        }
    }

    fn finish_exit(&self, ticket: u64) {
        let mut intent = self.intent.get();
        let release = intent.finish_exit(ticket, self.is_acquired());
        self.intent.set(intent);
        if release {
            self.detach_windows();
            self.instance.unlock();
        }
    }

    fn end(self: &Rc<Self>) {
        self.cancel_exit_timer();
        self.cancel_auth();
        if !matches!(self.intent.get(), LockIntent::Ending { .. }) {
            self.intent.set(LockIntent::Ending { relock: false });
            self.detach_windows();
        }
        // The signal precedes native teardown; don't start another lock in it.
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(session) = weak.upgrade() {
                let relock = session.intent.get() == (LockIntent::Ending { relock: true });
                (session.on_ended)(&session, relock);
            }
        });
    }

    fn detach_windows(&self) {
        // GTK 4.22.4 crashes in `gdk_wayland_toplevel_remove_from_session`
        // when "window-removed" fires for a window whose surface is already
        // gone, as happens for the lock surfaces during the C library's
        // teardown. Detaching the windows first skips that path; the
        // upstream NULL guard is unreleased (GNOME/gtk#8098).
        for window in self.windows.borrow().values() {
            if let Some(window) = window.window.upgrade() {
                window.set_application(None::<&Application>);
            }
        }
    }

    fn focus_active_entry(&self) {
        for window in self.windows.borrow().values() {
            if let (Some(gtk_window), Some(entry)) =
                (window.window.upgrade(), window.entry.upgrade())
                && gtk_window.is_active()
            {
                entry.grab_focus();
                return;
            }
        }
        // No output reported itself active yet (can happen right after
        // `locked` fires); focus the first one so typing is never lost.
        if let Some(window) = self.windows.borrow().values().next()
            && let Some(entry) = window.entry.upgrade()
        {
            entry.grab_focus();
        }
    }

    fn broadcast_status(&self, message: &str, error: bool) {
        for window in self.windows.borrow().values() {
            window.set_status(message, error);
        }
    }

    fn start_clock(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_seconds_local(1, move || {
            let Some(session) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            session.tick_clock();
            glib::ControlFlow::Continue
        });
        *self.clock_source.borrow_mut() = Some(source);
    }

    fn tick_clock(&self) {
        let (time, date) = clock_text();
        for window in self.windows.borrow().values() {
            if let Some(clock) = window.clock.upgrade() {
                clock.set_label(&time);
            }
            if let Some(date_label) = window.date.upgrade() {
                date_label.set_label(&date);
            }
        }
    }

    /// Shows a warning while Caps Lock is on, which is the single most
    /// common reason a correct password is rejected.
    fn watch_caps_lock(self: &Rc<Self>) {
        let Some(keyboard) = gdk::Display::default()
            .and_then(|display| display.default_seat())
            .and_then(|seat| seat.keyboard())
        else {
            return;
        };
        self.apply_caps_lock(keyboard.is_caps_locked());
        let weak = Rc::downgrade(self);
        let handler = keyboard.connect_caps_lock_state_notify(move |device| {
            if let Some(session) = weak.upgrade() {
                session.apply_caps_lock(device.is_caps_locked());
            }
        });
        *self.caps_handler.borrow_mut() = Some((keyboard, handler));
    }

    fn apply_caps_lock(&self, active: bool) {
        for window in self.windows.borrow().values() {
            if let Some(caps) = window.caps.upgrade() {
                caps.set_visible(active);
            }
        }
    }

    pub fn debug_state(&self) -> serde_json::Value {
        serde_json::json!({
            "outputs": self
                .windows
                .borrow()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            "attempts": self.attempts.get(),
            "authenticating": self.auth.borrow().is_some(),
            "compositor_locked": self.instance.is_locked(),
        })
    }

    /// Drops our references and stops our own timers; the library destroys
    /// the lock surfaces itself. Idempotent (`failed`/`unlocked` + `Drop`).
    fn teardown(&self) {
        self.cancel_exit_timer();
        self.cancel_auth();
        if let Some((keyboard, handler)) = self.caps_handler.borrow_mut().take() {
            keyboard.disconnect(handler);
        }
        if let Some(source) = self.clock_source.borrow_mut().take() {
            source.remove();
        }
        self.windows.borrow_mut().clear();
    }
}

fn copy_auth_answer(entry: &gtk::PasswordEntry) -> AuthAnswer {
    // SAFETY: GtkEditable returns borrowed, NUL-terminated UTF-8. Copy once
    // into a zeroizing String before GTK can replace its entry buffer.
    let answer = unsafe {
        let editable = entry.upcast_ref::<gtk::Editable>();
        glib::GStr::from_ptr(gtk::ffi::gtk_editable_get_text(editable.to_glib_none().0))
    };
    Zeroizing::new(answer.as_str().to_owned())
}

fn clock_text() -> (String, String) {
    let now = glib::DateTime::now_local().ok();
    let time = now
        .as_ref()
        .and_then(|now| now.format("%H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_default();
    let date = now
        .as_ref()
        .and_then(|now| now.format("%A, %e %B").ok())
        .map(|text| text.trim().to_string())
        .unwrap_or_default();
    (time, date)
}

fn animate_opacity(
    widget: &gtk::Widget,
    target: f64,
    duration_ms: u32,
    animation_generation: &Rc<Cell<u64>>,
) {
    let generation = animation_generation.get().wrapping_add(1);
    animation_generation.set(generation);
    let animation_generation = animation_generation.clone();
    let start_opacity = widget.opacity();
    let start_time = Cell::new(None::<i64>);
    let duration_us = i64::from(duration_ms) * 1_000;
    widget.add_tick_callback(move |widget, frame_clock| {
        if animation_generation.get() != generation {
            return glib::ControlFlow::Break;
        }
        let now = frame_clock.frame_time();
        let started = start_time.get().unwrap_or_else(|| {
            start_time.set(Some(now));
            now
        });
        let progress = ((now - started) as f64 / duration_us as f64).clamp(0.0, 1.0);
        widget.set_opacity(start_opacity + (target - start_opacity) * smoothstep(progress));
        if progress >= 1.0 {
            widget.set_opacity(target);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

fn smoothstep(progress: f64) -> f64 {
    progress * progress * (3.0 - 2.0 * progress)
}

fn power_button(icon: Icon, label: &str, style: IconStyle) -> gtk::Button {
    let content = gtk::Box::new(Orientation::Horizontal, 6);
    content.set_halign(Align::Center);
    content.append(&crate::ui::icon::icon_widget(icon, style));
    content.append(&gtk::Label::new(Some(label)));
    let button = gtk::Button::new();
    button.add_css_class("lock-power-button");
    button.set_tooltip_text(Some(label));
    button.set_child(Some(&content));
    button
}

fn system_info_text(info: &SystemInfoState) -> String {
    format!(
        "{} · {} · up {}",
        info.hostname,
        info.os_name,
        format_uptime(info.uptime_seconds)
    )
}

fn power_action_name(action: PowerAction) -> &'static str {
    match action {
        PowerAction::PowerOff => "power off",
        PowerAction::Suspend => "suspend",
        PowerAction::Reboot => "reboot",
    }
}

fn power_pending_message(action: PowerAction) -> &'static str {
    match action {
        PowerAction::PowerOff => "Powering off…",
        PowerAction::Suspend => "Suspending…",
        PowerAction::Reboot => "Rebooting…",
    }
}

impl Drop for LockSession {
    fn drop(&mut self) {
        self.teardown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a private Broadway GTK display"]
    fn lock_entries_follow_the_current_auth_conversation() {
        assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("broadway"));
        gtk::init().expect("initialize private Broadway display");
        let application = Application::new(None::<&str>, gtk::gio::ApplicationFlags::NON_UNIQUE);
        application
            .register(None::<&gtk::gio::Cancellable>)
            .unwrap();
        let system = SystemSnapshot::default();
        let animation = LockAnimation {
            enabled: false,
            duration_ms: 0,
        };
        let (requests, submitted) = async_channel::unbounded();
        let session = LockSession::new(
            &application,
            1.0,
            &system,
            None,
            animation,
            IconStyle::Symbolic,
            LockActions {
                submit: Rc::new(move |request| requests.try_send(request).is_ok()),
                power: Rc::new(|_, _| panic!("unexpected power request")),
                ended: Rc::new(|_, _| panic!("unexpected end of lock")),
                state_changed: Rc::new(|_| panic!("unexpected native lock change")),
            },
        );
        let make_output = |name: &str| {
            let (output, window) = LockWindow::new(
                &application,
                1.0,
                &system,
                None,
                animation,
                IconStyle::Symbolic,
            );
            let output = Rc::new(output);
            session.connect_window(&output);
            session
                .windows
                .borrow_mut()
                .insert(name.to_owned(), output.clone());
            (
                window,
                output.entry.upgrade().unwrap(),
                output.prompt.upgrade().unwrap(),
            )
        };
        let (_first_window, first, first_label) = make_output("first");
        let (_second_window, second, second_label) = make_output("second");
        let text =
            |entry: &gtk::PasswordEntry| entry.delegate().and_downcast::<gtk::Text>().unwrap();
        let entries = [
            (&first, &first_label, text(&first)),
            (&second, &second_label, text(&second)),
        ];
        assert_eq!(entries[0].2.buffer(), entries[1].2.buffer());
        let check_input = |enabled, message: Option<&str>, visible| {
            for (entry, label, text) in &entries {
                assert_eq!(entry.is_sensitive(), enabled);
                assert_eq!(entry.shows_peek_icon(), message.is_none());
                assert_eq!(text.is_visible(), visible);
                assert_eq!(label.get_visible(), message.is_some());
                assert!(label.label().as_str() == message.unwrap_or(""));
                assert!(entry.text().is_empty());
            }
        };
        let show_prompt = |generation, message: &str, echo| {
            session.prompt(
                generation,
                AuthPrompt {
                    message: message.to_owned(),
                    echo,
                },
            );
        };

        check_input(true, None, false);
        first.set_text("synthetic initial");
        assert!(second.text().as_str() == "synthetic initial");
        second.emit_by_name::<()>("activate", &[]);
        assert!(submitted.is_empty());
        // Broadway cannot acquire a lock. Exercise submission after the checked gate.
        session.submit_acquired(&second);
        let request = submitted.try_recv().expect("one initial request");
        check_input(false, None, false);

        let (generation, initial, answers) = request.test_conversation();
        assert!(
            initial
                .try_recv()
                .is_ok_and(|answer| answer.as_str() == "synthetic initial")
        );
        for (entry, message, echo, marker) in [
            (&first, "Hidden follow-up", false, "synthetic hidden"),
            (&second, "Visible follow-up", true, "synthetic visible"),
        ] {
            show_prompt(generation, message, echo);
            check_input(true, Some(message), echo);
            assert!(answers.is_empty());
            entry.set_text(marker);
            session.submit_acquired(entry);
            assert!(
                answers
                    .try_recv()
                    .is_ok_and(|answer| answer.as_str() == marker)
            );
            check_input(false, None, false);
            assert!(submitted.is_empty());
        }

        show_prompt(generation, "Queued follow-up", true);
        first.set_text("synthetic queued");
        session.submit_acquired(&first);
        assert_eq!(answers.len(), 1);
        assert!(session.request_lock());
        assert_eq!(
            answers.try_recv().err(),
            Some(async_channel::TryRecvError::Closed)
        );
        check_input(true, None, false);

        session.submit_acquired(&second);
        let next_request = submitted.try_recv().expect("one replacement request");
        let (current, next_initial, _) = next_request.test_conversation();
        assert_eq!(next_initial.len(), 1);
        assert_ne!(current, generation);
        show_prompt(generation, "Stale follow-up", true);
        session.resolve(generation, &Outcome::Granted);
        assert!(session.intent.get() == LockIntent::Hold);
        assert!(session.auth_is_current(current));
        check_input(false, None, false);

        show_prompt(current, "Current follow-up", false);
        check_input(true, Some("Current follow-up"), false);
        second.set_text("synthetic unsubmitted");
        assert!(session.request_lock());
        assert!(next_initial.is_empty());
        check_input(true, None, false);
    }

    #[test]
    fn relock_cancels_an_exit_even_after_another_exit_starts() {
        let mut intent = LockIntent::Hold;
        let mut native_calls = Vec::new();
        assert!(intent.request_unlock(1));
        intent.request_lock();
        assert!(intent.request_unlock(2));
        for ticket in [1, 2, 2] {
            if intent.finish_exit(ticket, true) {
                native_calls.push(("unlock", ticket));
            }
        }
        assert_eq!(native_calls, [("unlock", 2)]);
    }

    #[test]
    fn authorized_exit_waits_for_acquisition_and_relock_survives_native_teardown() {
        let mut intent = LockIntent::Hold;
        assert!(intent.request_unlock(1));
        assert!(!intent.finish_exit(1, false));
        assert!(matches!(intent, LockIntent::Exit { ready: true, .. }));
        assert!(intent.finish_exit(1, true));
        intent.request_lock();
        assert!(matches!(intent, LockIntent::Ending { relock: true }));
        assert!(!intent.accepts_auth(3, true, 3));
        assert!(!intent.request_unlock(2));
        assert!(matches!(intent, LockIntent::Ending { relock: false }));
    }

    #[test]
    fn recovery_exit_and_relock_reject_old_auth_events() {
        let mut intent = LockIntent::Hold;
        let old_attempt = 3;
        assert!(intent.accepts_auth(old_attempt, true, old_attempt));
        assert!(intent.request_unlock(1));
        assert!(!intent.accepts_auth(old_attempt, true, old_attempt));
        intent.request_lock();
        assert!(!intent.accepts_auth(0, false, old_attempt));
        assert!(!intent.accepts_auth(4, true, old_attempt));
        assert!(intent.accepts_auth(4, true, 4));
    }

    #[test]
    fn lock_animation_honors_disable_and_configured_duration() {
        assert_eq!(
            LockAnimation {
                enabled: false,
                duration_ms: 280,
            }
            .duration(),
            None
        );
        assert_eq!(
            LockAnimation {
                enabled: true,
                duration_ms: 280,
            }
            .duration(),
            Some(280)
        );
    }

    #[test]
    fn fade_easing_preserves_endpoints() {
        assert_eq!(smoothstep(0.0), 0.0);
        assert_eq!(smoothstep(0.5), 0.5);
        assert_eq!(smoothstep(1.0), 1.0);
    }
}
