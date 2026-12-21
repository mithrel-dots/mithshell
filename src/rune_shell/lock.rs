//! Compositor-enforced session lock: its policy and its surfaces.
mod backdrop;
mod capture;
mod recovery;
mod transport;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    os::fd::AsFd as _,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use async_channel::{Receiver, Sender};
use rune::{
    Cx, DisplayId, DisplayTarget, El, Key, KeyEvent, KeyPolicy, KeyboardDispatch, Mods,
    NativeDisplayId, OverlayInput, OverlayOptions, Pixels, PresentedOutcome, SecretInput,
    SessionLockEvent, TextEdit, Tx, WakeKey, WaylandSurface,
};
use serde_json::{Map, Value, json};
use zeroize::Zeroize;

use super::{
    ACTIONS, Shell,
    icons::Icon,
    kit::{self, Colors},
    outputs, services,
    styles::{self, Rgba, rgb},
    ui::{self, Frame, Me, State, Surface, View},
};
use crate::{
    config::{AppConfig, LockConfig, ShellConfig},
    lock::{
        self, AuthAnswer, AuthAttempt, AuthEvent, AuthRequest, LockIntent, Outcome,
        logind::{self, LogindCommand, LogindEvent, SleepDelay, TrustedUnlock, UnlockTarget},
    },
    motion::{Easing, Profile, scale_duration},
    state::{Palette, SystemSnapshot, WeatherState},
    system::{self, PowerAction},
};

fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

pub(super) struct Locker {
    active: Option<Rc<RefCell<Screen>>>,
    capturing: Option<Capturing>,
    /// Names each capture and lock, so that a late result can't reach a later one.
    last_id: u64,
    windows: HashMap<DisplayId, Surface<LockView>>,
    waiters: Vec<Sender<Result<(), String>>>,
    auth: Sender<AuthRequest>,
    logind: Sender<LogindCommand>,
    unlock_target: UnlockTarget,
    logind_session: Option<String>,
    authority_error: Option<String>,
    logind_error: Option<String>,
    inhibitor_error: Option<String>,
    sleep: Option<SleepDelay>,
    error: Option<String>,
    recovery: Option<recovery::RecoveryIntent>,
    claim: Option<std::fs::File>,
    watch: Option<capture::LockWatch>,
    presentation: Presentation,
}

struct Capturing {
    id: u64,
    request: capture::CaptureRequest,
    _task: ui::Task,
}

/// What the lock screen shows besides the login card.
#[derive(Clone)]
pub(super) struct Presentation {
    palette: Palette,
    system: SystemSnapshot,
    weather: Option<WeatherState>,
    shell: ShellConfig,
    animation: Duration,
    backdrop: LockConfig,
}

impl Presentation {
    pub(super) fn new(
        config: &AppConfig,
        palette: &Palette,
        system: &SystemSnapshot,
        weather: Option<&WeatherState>,
    ) -> Self {
        let animation = config.shell.motion.map_or_else(
            || Duration::from_millis(config.shell.animation_ms.into()),
            |motion| scale_duration(Duration::from_millis(280), motion.duration_scale),
        );
        Self {
            palette: palette.clone(),
            system: system.clone(),
            weather: weather.cloned(),
            shell: config.shell.clone(),
            animation,
            backdrop: config.lock.clone(),
        }
    }
}

/// Run on the shell's locker, if there is one.
fn on_locker(f: impl FnOnce(&mut Locker) + Send + 'static) {
    ui::post(move |shell, _| {
        if let Some(locker) = &mut shell.locker {
            f(locker);
        }
    });
}

/// Run on the lock `id` names, unless it ended.
fn on_screen(id: u64, f: impl FnOnce(&mut Screen) + Send + 'static) {
    on_locker(move |locker| {
        if let Some(active) = locker.active(id) {
            f(&mut active.borrow_mut());
        }
    });
}

/// Whether the compositor can lock the session. `rune::session_lock_supported` answers only after
/// the event loop's first turns, and the shell must not act before a pending lock blocks it.
/// If the compositor can't be asked, a lock request finds out.
pub(super) fn supported() -> bool {
    transport::connected()
        .ok()
        .and_then(|socket| capture::offers(socket, "ext_session_lock_manager_v1"))
        .unwrap_or(true)
}

impl Locker {
    /// Call only when global services are enabled. The PAM service is resolved once at startup.
    pub(super) fn start(config: &AppConfig, palette: &Palette) -> Self {
        let (tx, auth_events) = async_channel::unbounded();
        let auth =
            lock::start_authenticator(lock::service_name(config.lock.pam_service.as_deref()), tx);
        let (tx, logind_events) = async_channel::unbounded();
        let unlock_target = UnlockTarget::default();
        let recovery = transport::connected().and_then(recovery::RecoveryIntent::for_transport);
        let error = match recovery
            .as_ref()
            .map_err(|e| format!("{e:#}"))
            .and_then(|intent| intent.pending().map_err(|e| format!("{e:#}")))
        {
            Ok(false) => None,
            Ok(true) => Some("previous lock may still be active; request lock to recover".into()),
            Err(error) => Some(format!("cannot verify lock restart state: {error}")),
        };
        let authority_error = transport::connected()
            .and_then(|socket| unlock_target.bind_wayland_socket(socket.as_fd()))
            .err()
            .map(|e| format!("{e:#}"));
        let (logind, _) = logind::start_listener(tx, unlock_target.clone());
        ACTIONS.set_locked(error.is_some());
        services::listen(auth_events, |shell, event| {
            if let Some(active) = shell.locker.as_ref().and_then(|l| l.active.as_ref()) {
                active.borrow_mut().auth_event(event);
            }
        });
        services::listen(logind_events, |shell, event| {
            if let Some(locker) = &mut shell.locker {
                locker.logind_event(event);
            }
        });
        Self {
            active: None,
            capturing: None,
            last_id: 0,
            windows: HashMap::new(),
            waiters: vec![],
            auth,
            logind,
            unlock_target,
            logind_session: None,
            authority_error,
            logind_error: None,
            inhibitor_error: None,
            sleep: None,
            error,
            recovery: recovery.ok(),
            claim: None,
            watch: transport::connected().ok().map(capture::LockWatch::start),
            presentation: Presentation::new(config, palette, &SystemSnapshot::default(), None),
        }
    }

    pub(super) fn set_presentation(&mut self, presentation: Presentation) {
        self.presentation = presentation;
        if let Some(active) = &self.active {
            let mut screen = active.borrow_mut();
            screen.presentation = self.presentation.clone();
            screen.notify();
        }
    }

    fn blocks_actions(&self) -> bool {
        self.active.is_some()
            || self.capturing.is_some()
            || self.sleep.is_some()
            || self.error.is_some()
    }

    /// Tell the shell whether its actions are blocked, once it isn't borrowed.
    fn notify(&self) {
        ui::defer(|shell: &mut Shell, _| {
            if let Some(blocked) = shell.locker.as_ref().map(Self::blocks_actions) {
                shell.set_lock_blocked(blocked);
            }
        });
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn active(&self, id: u64) -> Option<Rc<RefCell<Screen>>> {
        self.active
            .clone()
            .filter(|active| active.borrow().id == id)
    }

    /// The receiver resolves successfully only after this compositor acknowledged protection.
    pub(super) fn request_lock(&mut self) -> Result<Receiver<Result<(), String>>> {
        let (tx, rx) = async_channel::bounded(1);
        if let Some(active) = self.active.clone() {
            ensure!(
                !active.borrow().lost,
                "lock authority lost; compositor recovery required"
            );
            self.unlock_target.renew();
            active.borrow_mut().hold(self.sleep.is_some());
            if active.borrow().held() {
                let _ = tx.try_send(Ok(()));
                self.acknowledge_sleep();
                return Ok(rx);
            }
        } else if self.capturing.is_none() || self.sleep.is_some() {
            self.start_request().inspect_err(|e| {
                self.error = Some(e.to_string());
                self.notify();
            })?;
        }
        self.waiters.retain(|waiter| !waiter.is_closed());
        self.waiters.push(tx);
        Ok(rx)
    }

    fn start_request(&mut self) -> Result<()> {
        let deadline = Instant::now() + backdrop::CAPTURE_BUDGET;
        // Claim and arm before capture so a restart takes the recovery path.
        let capture = self.sleep.is_none()
            && self.error.is_none()
            && self.presentation.backdrop.blur_downscale != 0;
        let recovering = self.claim_and_arm()?;
        if capture && !recovering && Instant::now() < deadline {
            let (tx, rx) = async_channel::bounded(1);
            if let Some(request) = self.capture(deadline, move |images| {
                let _ = tx.try_send(images);
            }) {
                let id = self.next_id();
                let settings = self.presentation.backdrop.clone();
                let task = ui::spawn(async move {
                    let images = backdrop::prepare(rx, settings, deadline).await;
                    on_locker(move |locker| locker.captured(id, images, deadline));
                });
                self.capturing = Some(Capturing {
                    id,
                    request,
                    _task: task,
                });
                self.notify();
                return Ok(());
            }
        }
        self.begin(backdrop::Backdrops::default());
        Ok(())
    }

    fn capture(
        &self,
        deadline: Instant,
        notify: impl FnOnce(Vec<capture::CaptureFrame>) + Send + 'static,
    ) -> Option<capture::CaptureRequest> {
        let outputs = outputs::all()
            .into_iter()
            .filter_map(|display| match display.native_id()? {
                NativeDisplayId::Wayland(name) => Some((name, display.id?)),
                _ => None,
            })
            .collect();
        let socket = transport::connected().ok()?;
        self.watch
            .as_ref()?
            .capture(socket, outputs, deadline, notify)
    }

    fn captured(&mut self, id: u64, images: backdrop::Backdrops, deadline: Instant) {
        // A cancelled capture may have queued this before its task was dropped.
        let Some(capturing) = self.capturing.as_ref().filter(|c| c.id == id) else {
            return;
        };
        let images = if capturing.request.is_current() {
            backdrop::before_deadline(images, Instant::now(), deadline)
        } else {
            backdrop::Backdrops::default()
        };
        self.begin(images);
    }

    fn claim_and_arm(&mut self) -> Result<bool> {
        ACTIONS.set_locked(true);
        let recovery = self
            .recovery
            .as_ref()
            .context("cannot persist lock restart state")?;
        let claim = self.claim.take().map_or_else(|| recovery.claim(), Ok)?;
        let pending = recovery.pending()?;
        recovery.arm()?;
        self.claim = Some(claim);
        Ok(pending)
    }

    fn begin(&mut self, images: backdrop::Backdrops) {
        // Cancel the auxiliary connection before requesting the primary lock.
        self.capturing.take();
        let id = self.next_id();
        let native = ui::app().lock_session(move |event| {
            on_locker(move |locker| locker.wire(id, event));
        });
        self.unlock_target.begin();
        let visible =
            images.len() == 0 && (self.presentation.animation.is_zero() || ui::reduce_motion());
        self.active = Some(Rc::new(RefCell::new(Screen {
            id,
            unlock: Box::new(move || native.unlock()),
            acquired: false,
            lost: false,
            sleeping: self.sleep.is_some(),
            intent: LockIntent::Hold,
            exit_ticket: 0,
            exit_frames: None,
            exit_limit: None,
            windows: HashMap::new(),
            cards: HashSet::new(),
            motion: Fade::settled(f32::from(visible)),
            backdrops: images,
            authority: None,
            auth: self.auth.clone(),
            attempt: None,
            entry: new_answer(),
            peek: None,
            overflowed: false,
            attempts: 0,
            message: String::new(),
            error: false,
            power_pending: false,
            caps: false,
            presentation: self.presentation.clone(),
        })));
        self.error = None;
        // The compositor waits for a frame on every output before it confirms the lock. Rune
        // sends the lock request ahead of the surfaces queued behind it.
        self.outputs();
        self.notify();
    }

    /// Outputs came, went or changed. Must run before other surfaces react.
    pub(super) fn outputs(&mut self) {
        let Some(active) = self.active.clone() else {
            return;
        };
        let displays = outputs::all();
        active.borrow_mut().backdrops.retain_live(&displays);
        if active.borrow().lost || matches!(active.borrow().intent, LockIntent::Ending { .. }) {
            return;
        }
        self.error = None;
        self.windows.retain(|id, _| {
            let live = displays
                .iter()
                .any(|display| display.id.as_ref() == Some(id));
            if !live {
                active.borrow_mut().remove_window(id);
            }
            live
        });
        // Never filter by configured shell monitors, names, focus or Hyprland IPC.
        for display in &displays {
            let Some(id) = display.id.clone() else {
                continue;
            };
            if self.windows.contains_key(&id) {
                continue;
            }
            let size = [display.size.0, display.size.1]
                .map(|side| (f64::from(side) / display.scale).max(1.) as f32);
            let options = OverlayOptions {
                display: DisplayTarget::Id(id.clone()),
                input: OverlayInput::All,
                keys: KeyPolicy::OnDemand,
                ..Default::default()
            };
            let spec = ui::spec("mithshell-lock", (size[0], size[1]))
                .options(options)
                // Keys that wait for a frame are lost with an output that goes away before it.
                .keyboard_dispatch(KeyboardDispatch::Immediate)
                .wayland(WaylandSurface::SessionLock);
            let view = LockView::new(active.clone(), id.clone(), display.name.clone());
            let surface = Surface::open(spec, view);
            active
                .borrow_mut()
                .add_window(id.clone(), surface.handle().clone());
            self.windows.insert(id, surface);
        }
        // Select cards only after opening the protective surface on every output.
        self.select_cards(&active);
        self.notify();
    }

    fn select_cards(&self, active: &RefCell<Screen>) {
        let displays = outputs::all();
        let cards = card_windows(
            &self.presentation.shell,
            displays.iter().filter_map(|display| {
                let id = display.id.as_ref()?;
                self.windows
                    .contains_key(id)
                    .then(|| (id.clone(), display.name.as_deref()))
            }),
        );
        let mut screen = active.borrow_mut();
        screen.cards = cards;
        screen.notify();
    }

    /// The compositor must keep an output without a usable lock surface blank.
    fn surface_failed(&mut self, id: u64, output: &DisplayId, error: &str) {
        let Some(active) = self.active(id) else {
            return;
        };
        self.error = Some(format!("cannot open lock surface: {error}"));
        self.windows.remove(output);
        active.borrow_mut().remove_window(output);
        self.select_cards(&active);
        self.notify();
    }

    fn acknowledge_sleep(&self) {
        if let Some(delay) = &self.sleep {
            delay.acknowledge_locked();
        }
    }

    fn reply(&mut self, verdict: Result<(), String>) {
        for waiter in self.waiters.drain(..) {
            let _ = waiter.try_send(verdict.clone());
        }
    }

    fn hint(&self, locked: bool) {
        if let Some(hint) = self.unlock_target.locked_hint(locked) {
            let _ = self.logind.try_send(hint);
        }
    }

    fn wire(&mut self, id: u64, event: SessionLockEvent) {
        let Some(active) = self.active(id) else {
            return;
        };
        let acquired = active.borrow().acquired;
        match event {
            SessionLockEvent::Locked => {
                {
                    let mut screen = active.borrow_mut();
                    screen.acquired = true;
                    if screen.intent == LockIntent::Hold {
                        screen.fade_to(1.);
                    }
                    if let LockIntent::Exit {
                        ticket,
                        ready: true,
                    } = screen.intent
                    {
                        screen.finish_exit(ticket);
                    }
                    screen.notify();
                }
                self.hint(true);
                if active.borrow().held() {
                    self.acknowledge_sleep();
                    self.reply(Ok(()));
                } else {
                    self.reply(Err("lock request was superseded by an unlock".into()));
                }
            }
            SessionLockEvent::ConnectionLost => {
                self.unlock_target.renew();
                active.borrow_mut().lose();
                let error = "lost compositor lock authority; recovery required".to_owned();
                self.error = Some(error.clone());
                self.reply(Err(error));
            }
            SessionLockEvent::Unlocked => self.released(&active, false),
            // The compositor ended a lock nobody asked it to end, and Rune had to answer with an
            // unlock. The session is open: lock it again, and publish no unlock.
            SessionLockEvent::Finished if acquired => {
                let ending = matches!(active.borrow().intent, LockIntent::Ending { .. });
                self.released(&active, !ending);
            }
            SessionLockEvent::Finished => {
                self.denied(&active, "the compositor denied the lock request".to_owned());
            }
            SessionLockEvent::Unsupported(reason) => {
                self.denied(&active, format!("cannot lock the session: {reason}"));
            }
            _ => return,
        }
        ACTIONS.set_locked(self.blocks_actions());
        self.notify();
    }

    fn retire(&mut self, active: &RefCell<Screen>) {
        self.unlock_target.clear();
        {
            let mut screen = active.borrow_mut();
            screen.retire();
            screen.backdrops.clear();
            screen.windows.clear();
        }
        self.windows.clear();
        self.active.take();
    }

    fn denied(&mut self, active: &RefCell<Screen>, error: String) {
        self.retire(active);
        self.claim.take();
        self.error = Some(error.clone());
        self.reply(Err(error));
    }

    fn released(&mut self, active: &RefCell<Screen>, revoked: bool) {
        if let Some(watch) = &self.watch {
            watch.released();
        }
        let relock = revoked || active.borrow().intent.relock_after_release(None);
        if !relock && self.sleep.is_none() {
            self.hint(false);
        }
        self.retire(active);
        self.error = None;
        if relock || self.sleep.is_some() {
            self.begin(backdrop::Backdrops::default());
        } else {
            if let Some(recovery) = &self.recovery
                && let Err(error) = recovery.released()
            {
                self.error = Some(format!("cannot clear lock recovery state: {error}"));
            }
            self.claim.take();
            self.reply(Err("lock was released".to_owned()));
        }
    }

    fn logind_event(&mut self, event: LogindEvent) {
        match event {
            LogindEvent::LockRequested => {
                let _ = self.request_lock();
            }
            LogindEvent::UnlockRequested(authority) => {
                if let Some(active) = &self.active
                    && authority.is_current()
                    && self.sleep.is_none()
                {
                    active.borrow_mut().begin_exit(Some(authority));
                }
            }
            LogindEvent::PreparingForSleep(delay) => {
                self.sleep = Some(delay);
                let _ = self.request_lock();
            }
            LogindEvent::Resumed => {
                self.sleep = None;
                let _ = self.request_lock();
            }
            LogindEvent::SleepInhibitor { error } => self.inhibitor_error = error,
            LogindEvent::Connected {
                session_path,
                preparing_for_sleep,
                authority_error,
            } => {
                self.logind_session = Some(session_path);
                self.authority_error = authority_error;
                self.logind_error = None;
                if !preparing_for_sleep && self.sleep.take().is_some() {
                    let _ = self.request_lock();
                }
                // Unknown is not unlocked. Don't publish a false hint at daemon startup or on loss.
                let locked = self.active.as_ref().is_some_and(|active| {
                    let screen = active.borrow();
                    screen.acquired && !screen.lost
                });
                if locked {
                    self.hint(true);
                }
            }
            LogindEvent::Unavailable { message } => {
                self.logind_session = None;
                self.logind_error = Some(message);
            }
        }
        self.notify();
    }

    /// The `lock` and `logind` fields of the status command.
    pub(super) fn status(&self) -> Map<String, Value> {
        let lock = self.active.as_ref().map(|active| {
            let s = active.borrow();
            let displays = outputs::all();
            let mut outputs: Vec<_> = self
                .windows
                .keys()
                .map(|id| {
                    let display = displays.iter().find(|d| d.id.as_ref() == Some(id));
                    let name = display.and_then(|d| d.name.clone());
                    name.unwrap_or_else(|| match display.and_then(rune::Display::native_id) {
                        Some(NativeDisplayId::Wayland(global)) => format!("wl_output@{global}"),
                        _ => "wl_output".into(),
                    })
                })
                .collect();
            outputs.sort_unstable();
            json!({"compositor_locked": (!s.lost).then_some(s.acquired), "authority_lost": s.lost,
                "attempts": s.attempts, "authenticating": s.attempt.is_some(),
                "awaiting_reply": s.attempt.as_ref().is_some_and(|a| a.prompt().is_some()),
                "releasing": s.intent != LockIntent::Hold,
                "release_sent": matches!(s.intent, LockIntent::Ending { .. }) && !s.lost,
                "outputs": outputs})
        });
        let backdrop_outputs = self
            .active
            .as_ref()
            .map_or(0, |active| active.borrow().backdrops.len());
        let Value::Object(status) = json!({"lock_supported":rune::session_lock_supported(), "lock":lock, "lock_error":self.error, "lock_blocked":self.blocks_actions(), "lock_backdrop_outputs": backdrop_outputs,
            "logind":{"session":self.logind_session, "authority_error":self.authority_error,
            "error":self.logind_error, "inhibitor_error":self.inhibitor_error,
            "preparing_for_sleep":self.sleep.is_some()}})
        else {
            unreachable!()
        };
        status
    }
}

// One allocation for the entire edit. Reallocating a growing String would leave old
// copies of the prefix in the allocator. Never silently submit a truncated answer.
const MAX_ANSWER: usize = 4096;
fn new_answer() -> AuthAnswer {
    AuthAnswer::new(String::with_capacity(MAX_ANSWER))
}

/// One lock, shown on every output. All of them edit the same answer, so it can't live in one
/// surface's `SecretInput`; Rune's input would also take a paste, which a stranger could reveal.
struct Screen {
    id: u64,
    unlock: Box<dyn Fn()>,
    acquired: bool,
    lost: bool,
    sleeping: bool,
    intent: LockIntent,
    exit_ticket: u64,
    exit_frames: Option<HashSet<DisplayId>>,
    exit_limit: Option<ui::Task>,
    windows: HashMap<DisplayId, ui::Handle>,
    cards: HashSet<DisplayId>,
    motion: Fade,
    backdrops: backdrop::Backdrops,
    authority: Option<TrustedUnlock>,
    auth: Sender<AuthRequest>,
    attempt: Option<AuthAttempt>,
    entry: AuthAnswer,
    peek: Option<DisplayId>,
    overflowed: bool,
    attempts: u32,
    message: String,
    error: bool,
    power_pending: bool,
    /// The keyboard only tells the focused surface about caps lock, so the last change counts.
    caps: bool,
    presentation: Presentation,
}

struct Fade {
    from: f32,
    to: f32,
    start: Instant,
    profile: Profile,
}

impl Fade {
    fn settled(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            start: Instant::now(),
            profile: Profile::CONTENT_IN.with_timing(false, None),
        }
    }

    fn sample(&self, now: Instant) -> (f32, bool) {
        let elapsed = now.saturating_duration_since(self.start);
        let p = self.profile.progress(elapsed) as f32;
        (
            self.from + (self.to - self.from) * p,
            !self.profile.is_complete(elapsed),
        )
    }

    fn toward(&mut self, to: f32, now: Instant, duration: Duration) {
        let (from, _) = self.sample(now);
        *self = Self {
            from,
            to,
            start: now,
            profile: Profile {
                duration: if from == to { Duration::ZERO } else { duration },
                easing: Easing::Standard,
            },
        };
    }
}

impl Screen {
    fn notify(&self) {
        for window in self.windows.values() {
            window.update(|_, _| {});
        }
    }

    fn add_window(&mut self, id: DisplayId, window: ui::Handle) {
        if let Some(frames) = &mut self.exit_frames {
            frames.insert(id.clone());
        }
        self.windows.insert(id, window);
    }

    fn remove_window(&mut self, id: &DisplayId) {
        self.windows.remove(id);
        self.exit_frame(id, self.exit_ticket);
    }

    fn fade_to(&mut self, to: f32) {
        let duration = if ui::reduce_motion() {
            Duration::ZERO
        } else {
            self.presentation.animation
        };
        self.motion.toward(to, Instant::now(), duration);
    }

    fn held(&self) -> bool {
        self.acquired && !self.lost && self.intent == LockIntent::Hold
    }
    fn editable(&self) -> bool {
        self.held() && !self.sleeping && self.attempt.as_ref().is_none_or(|a| a.prompt().is_some())
    }
    fn retire(&mut self) {
        self.attempt.take();
        self.entry.zeroize();
        self.peek = None;
        self.overflowed = false;
        self.authority.take();
        self.message.clear();
        self.error = false;
        self.notify();
    }
    fn lose(&mut self) {
        self.lost = true;
        self.exit_frames.take();
        self.backdrops.clear();
        self.retire();
        self.message = "Lock authority lost; use session recovery".to_owned();
    }
    fn hold(&mut self, sleeping: bool) {
        let was_exiting = matches!(self.intent, LockIntent::Exit { .. });
        self.intent.request_lock();
        self.exit_frames.take();
        if was_exiting && self.acquired {
            self.fade_to(1.);
        }
        self.sleeping = sleeping;
        self.retire();
    }
    fn submit(&mut self) {
        if !self.editable() || self.overflowed {
            return;
        }
        self.peek = None;
        let answer = std::mem::replace(&mut self.entry, new_answer());
        self.message = if self.attempt.is_none() && answer.is_empty() {
            "Checking security key…"
        } else {
            "Authenticating…"
        }
        .into();
        self.error = false;
        if let Some(attempt) = self.attempt.as_mut() {
            if !attempt.answer(|| answer) {
                self.attempt.take();
                self.message = "Authentication unavailable".into();
                self.error = true;
            }
        } else {
            let (request, attempt) = AuthAttempt::begin(answer);
            if self.auth.force_send(request).is_ok() {
                self.attempt = Some(attempt);
            } else {
                self.message = "Authentication unavailable".into();
                self.error = true;
            }
        }
        self.notify();
    }
    fn auth_event(&mut self, event: AuthEvent) {
        let Some(attempt) = &mut self.attempt else {
            return;
        };
        let generation = match &event {
            AuthEvent::Result { generation, .. }
            | AuthEvent::Progress { generation, .. }
            | AuthEvent::Prompt { generation, .. } => *generation,
        };
        if self.lost
            || self.sleeping
            || !self
                .intent
                .accepts_auth(attempt.generation(), self.acquired, generation)
        {
            return;
        }
        match event {
            AuthEvent::Prompt { prompt, .. } => {
                if attempt.set_prompt(prompt) {
                    self.message.clear();
                }
            }
            AuthEvent::Progress { message, .. } => self.message = message,
            AuthEvent::Result {
                outcome: Outcome::Granted,
                ..
            } => self.begin_exit(None),
            AuthEvent::Result { outcome, .. } => {
                self.retire();
                self.error = true;
                self.message = match outcome {
                    Outcome::Denied(message) => {
                        self.attempts = self.attempts.saturating_add(1);
                        if self.attempts > 1 {
                            format!("{message} ({} failed attempts)", self.attempts)
                        } else {
                            message
                        }
                    }
                    _ => "Authentication unavailable; try again or use session recovery".into(),
                };
            }
        }
        self.notify();
    }
    fn begin_exit(&mut self, authority: Option<TrustedUnlock>) {
        if self.sleeping || self.lost {
            return;
        }
        let ticket = self
            .exit_ticket
            .checked_add(1)
            .expect("exit ticket exhausted");
        if !self.intent.request_unlock(ticket) {
            return;
        }
        self.retire();
        self.authority = authority;
        self.exit_ticket = ticket;
        self.fade_to(0.);
        let duration = self.motion.profile.duration;
        if self.windows.is_empty() || (duration.is_zero() && self.backdrops.len() == 0) {
            self.finish_exit(ticket);
        } else {
            self.exit_frames = Some(self.windows.keys().cloned().collect());
            // A disabled or failed output may never deliver another frame.
            // Bound the visual wait; only the existing grant can release.
            let id = self.id;
            let limit = duration + Duration::from_millis(100);
            self.exit_limit = Some(ui::after(limit, move |shell, _| {
                if let Some(active) = shell.locker.as_ref().and_then(|l| l.active(id)) {
                    active.borrow_mut().complete_exit_visual(ticket);
                }
            }));
            self.notify();
        }
    }
    fn exit_frame(&mut self, id: &DisplayId, ticket: u64) {
        if self.exit_ticket == ticket
            && let Some(frames) = &mut self.exit_frames
        {
            frames.remove(id);
            if frames.is_empty() {
                self.complete_exit_visual(ticket);
            }
        }
    }

    fn complete_exit_visual(&mut self, ticket: u64) {
        if self.exit_ticket == ticket && self.exit_frames.take().is_some() {
            self.finish_exit(ticket);
        }
    }

    fn finish_exit(&mut self, ticket: u64) {
        if self.lost || self.sleeping || self.exit_ticket != ticket {
            return;
        }
        if self.authority.as_ref().is_some_and(|a| !a.is_current()) {
            self.hold(false);
        } else if !self.acquired {
            self.intent.finish_exit(ticket, false);
        } else if let Some(grant) = self.authority.take() {
            let id = self.id;
            ui::detach(async move {
                let grant = grant.revalidate().await;
                on_screen(id, move |s| {
                    if s.intent
                        != (LockIntent::Exit {
                            ticket,
                            ready: true,
                        })
                        || s.sleeping
                        || s.lost
                    {
                        return;
                    }
                    if grant.is_some_and(|grant| grant.is_validated()) {
                        s.release(ticket);
                    } else {
                        s.hold(false);
                    }
                });
            });
            self.intent = LockIntent::Exit {
                ticket,
                ready: true,
            };
        } else {
            self.release(ticket);
        }
    }

    fn release(&mut self, ticket: u64) {
        if self.intent.finish_exit(ticket, self.acquired) {
            (self.unlock)();
        }
        self.notify();
    }

    /// A key typed into the entry on `output`.
    fn edit(&mut self, event: &KeyEvent, repeat: bool, output: &DisplayId) {
        if !self.editable() || self.overflowed {
            return;
        }
        match &event.key {
            Key::Function(2) if !repeat && event.mods == Mods::default() => {
                self.toggle_peek(output);
            }
            Key::Enter if !repeat => self.submit(),
            Key::Backspace => {
                if let Some((offset, _)) = self.entry.char_indices().next_back() {
                    self.entry[offset..].zeroize();
                    self.entry.truncate(offset);
                }
            }
            Key::Text(text)
                if !(event.mods.ctrl || event.mods.cmd || event.mods.logo)
                    && !text.chars().any(char::is_control) =>
            {
                if self.entry.len() + text.len() > MAX_ANSWER {
                    self.retire();
                    self.overflowed = true;
                    self.error = true;
                    self.message = "Answer too long; press Escape to start again".into();
                } else {
                    self.entry.push_str(text);
                    // Echo follows local typing; refocusing alone must not reveal a draft.
                    if self
                        .attempt
                        .as_ref()
                        .and_then(AuthAttempt::prompt)
                        .is_some_and(|prompt| prompt.echo)
                    {
                        self.peek = Some(output.clone());
                    }
                }
            }
            _ => {}
        }
    }

    fn toggle_peek(&mut self, output: &DisplayId) {
        if self.editable() && self.attempt.is_none() {
            self.peek = (self.peek.as_ref() != Some(output)).then(|| output.clone());
            self.notify();
        }
    }

    fn power(&mut self, action: PowerAction) {
        if !self.held() || self.sleeping || self.power_pending {
            return;
        }
        self.power_pending = true;
        self.message = match action {
            PowerAction::PowerOff => "Powering off…",
            PowerAction::Reboot => "Rebooting…",
            PowerAction::Suspend => "Suspending…",
        }
        .into();
        self.error = false;
        self.notify();
        let id = self.id;
        ui::detach(async move {
            let result = ui::background(move || system::request_power(action))
                .await
                .unwrap_or_else(|| Err(anyhow::anyhow!("cannot start the request")));
            on_screen(id, move |s| {
                match result {
                    Ok(()) if action == PowerAction::Suspend => {
                        s.power_pending = false;
                        s.message = "Suspend requested".into();
                    }
                    Ok(()) => {}
                    Err(e) => {
                        s.power_pending = false;
                        s.message = format!("Power request failed: {e}");
                        s.error = true;
                    }
                }
                s.notify();
            });
        });
    }
}

/// Keep the prompt reachable if all configured monitors disappear or fail to open.
fn card_windows<'a>(
    shell: &ShellConfig,
    windows: impl Iterator<Item = (DisplayId, Option<&'a str>)>,
) -> HashSet<DisplayId> {
    let (selected, others): (Vec<_>, Vec<_>) =
        windows.partition(|(_, name)| shell.shows_on(name.unwrap_or_default()));
    let visible = if selected.is_empty() {
        others
    } else {
        selected
    };
    visible.into_iter().map(|(id, _)| id).collect()
}

const ENTRY: &str = "lock-entry";
const PEEK: &str = "peek-password";
const CLOCK_WAKE: WakeKey = WakeKey::new(1);
const CAPS_WAKE: WakeKey = WakeKey::new(2);

#[derive(Clone, Debug, Default, PartialEq)]
struct Clock {
    time: String,
    date: String,
    user: &'static str,
}

impl Clock {
    fn now() -> Self {
        let now = glib::DateTime::now_local().ok();
        let format = |format| {
            now.as_ref()
                .and_then(|t| t.format(format).ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        Self {
            time: format("%H:%M"),
            date: format("%A, %e %B"),
            user: lock::user_label(),
        }
    }
}

/// The lock on one output.
struct LockView {
    screen: Rc<RefCell<Screen>>,
    id: DisplayId,
    monitor: String,
    me: Option<Me<Self>>,
    clock: Clock,
    window_focused: bool,
    entry_focused: bool,
    /// Always empty: it makes the entry a password field to assistive technology, while every key
    /// goes to the shared answer.
    field: SecretInput,
    caps: bool,
    hovered: Option<PowerAction>,
    moving: bool,
    presented: Presented,
    /// The exit whose last frame this output reports.
    exit_reported: Option<u64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Presented {
    No,
    Asked,
    Yes,
}

impl LockView {
    fn new(screen: Rc<RefCell<Screen>>, id: DisplayId, monitor: Option<String>) -> Self {
        Self {
            screen,
            id,
            monitor: monitor.unwrap_or_default(),
            me: None,
            clock: Clock::now(),
            window_focused: false,
            // Without a focused element, keys go to the shared entry.
            entry_focused: true,
            field: SecretInput::empty(),
            caps: false,
            hovered: None,
            moving: false,
            presented: Presented::No,
            exit_reported: None,
        }
    }

    fn amount(&self, screen: &Screen) -> (f32, bool) {
        let first_capture_frame =
            screen.backdrops.get(&self.id).is_some() && self.presented != Presented::Yes;
        if screen.lost {
            (1., false)
        } else if first_capture_frame {
            (0., screen.acquired && screen.intent == LockIntent::Hold)
        } else if ui::reduce_motion() {
            (screen.motion.to, false)
        } else {
            screen.motion.sample(Instant::now())
        }
    }

    fn hide_peek(&mut self) {
        let mut screen = self.screen.borrow_mut();
        if screen.peek.as_ref() == Some(&self.id) {
            screen.peek = None;
        }
    }

    fn can_show_answer(&self, screen: &Screen) -> bool {
        screen.editable()
            && self.window_focused
            && self.entry_focused
            && screen.peek.as_ref() == Some(&self.id)
    }

    fn toggle_peek(&mut self, tx: &mut Tx) {
        if self.window_focused {
            self.screen.borrow_mut().toggle_peek(&self.id);
            tx.focus(ENTRY, false);
        }
    }

    fn first_frame(&mut self, outcome: PresentedOutcome) {
        self.presented = if outcome.is_presented() {
            Presented::Yes
        } else {
            Presented::No
        };
    }

    fn last_frame(&mut self, ticket: u64, outcome: PresentedOutcome) {
        let mut screen = self.screen.borrow_mut();
        if outcome.is_presented() {
            screen.exit_frame(&self.id, ticket);
        } else if screen.exit_ticket == ticket && screen.exit_frames.is_some() {
            // The next poll asks again.
            self.exit_reported = None;
        }
    }
}

impl View for LockView {
    fn attached(&mut self, me: &Me<Self>) {
        self.me = Some(me.clone());
    }

    fn poll(&mut self, tx: &mut Tx) -> Frame {
        let me = self.me.clone().expect("the surface is attached");
        tx.wake_after_key(CLOCK_WAKE, Duration::from_secs(1));
        if self.presented == Presented::No {
            self.presented = Presented::Asked;
            tx.after_presented(me.on_with(|view, outcome, _| view.first_frame(outcome)));
        }
        let shared = self.screen.clone();
        let mut screen = shared.borrow_mut();
        let caps = tx.key_modifier_state().caps_lock();
        if std::mem::replace(&mut self.caps, caps) != caps {
            screen.caps = caps;
            screen.notify();
        }
        let unfocused = tx.focused().is_none();
        let entry_focused = matches!(tx.focused(), None | Some(ENTRY));
        if unfocused && screen.cards.contains(&self.id) {
            tx.focus_when_shown(ENTRY, false);
        }
        let clock = Clock::now();
        let (_, moving) = self.amount(&screen);
        let changed =
            (&clock, entry_focused, moving) != (&self.clock, self.entry_focused, self.moving);
        (self.clock, self.entry_focused, self.moving) = (clock, entry_focused, moving);
        if moving {
            return Frame::Moving;
        }
        let ticket = screen.exit_ticket;
        let leaving = screen
            .exit_frames
            .as_ref()
            .is_some_and(|frames| frames.contains(&self.id));
        if leaving && self.exit_reported != Some(ticket) {
            self.exit_reported = Some(ticket);
            tx.after_presented(
                me.on_with(move |view, outcome, _| view.last_frame(ticket, outcome)),
            );
            return Frame::Changed;
        }
        if changed { Frame::Changed } else { Frame::Idle }
    }

    /// Nothing here may reach the shell: every key is used, except those that move the focus or
    /// press a focused button.
    fn key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if event.key == Key::CapsLock {
            // The new state follows the key.
            tx.wake_after_key(CAPS_WAKE, Duration::from_millis(30));
        }
        let on_entry = matches!(tx.focused(), None | Some(ENTRY));
        let mut screen = self.screen.borrow_mut();
        if !screen.held() || screen.sleeping {
            return true;
        }
        match &event.key {
            Key::Tab => {
                screen.peek = None;
                return false;
            }
            Key::Escape => {
                screen.retire();
                tx.focus(ENTRY, false);
            }
            _ if on_entry => screen.edit(event, tx.key_repeat(), &self.id),
            Key::Enter => return false,
            Key::Text(text) if text == " " => return false,
            _ => {}
        }
        screen.notify();
        true
    }

    fn refused(&mut self, error: &str) -> bool {
        let (id, output, error) = (self.screen.borrow().id, self.id.clone(), error.to_owned());
        on_locker(move |locker| locker.surface_failed(id, &output, &error));
        true
    }

    fn view(&self, me: &Me<Self>, _: &TextEdit, cx: &mut Cx<State>) -> El {
        let screen = self.screen.borrow();
        let (width, height) = cx.window_size();
        let (amount, _) = self.amount(&screen);
        let layer = || rune::el().absolute(0., 0.).size(width, height);
        // The root stays opaque even if an image cannot be uploaded.
        let mut root = rune::row()
            .size(width, height)
            .center()
            .fill(rgb(0).into())
            .on_window_focus(me.on_with(|view, focused, _| {
                view.window_focused = focused;
                if !focused {
                    view.hide_peek();
                }
            }));
        if let Some(backdrop) = screen.backdrops.get(&self.id) {
            let texture = |image: &Pixels| layer().pixels(image);
            root = root.child(texture(&backdrop.sharp));
            if let Some(blurred) = backdrop.blurred.as_ref().filter(|_| amount > 0.) {
                root = root.child(texture(blurred).opacity(amount));
            }
            root = root.child(layer().fill(rgb(0).alpha(backdrop.dim * amount).into()));
        }
        if !screen.cards.contains(&self.id) {
            return root;
        }
        let card = self.card(&screen, me, width);
        root.child(rune::row().max_w_full().opacity(amount).child(card))
    }
}

impl LockView {
    fn card(&self, screen: &Screen, me: &Me<Self>, width: f32) -> El {
        let presentation = &screen.presentation;
        let palette = &presentation.palette;
        let colors = Colors::from(palette);
        let scale = presentation.shell.scale_for(&self.monitor, width);
        let rem = 16. * scale;
        let density = if scale >= 1.6 {
            ".scale-large"
        } else if scale >= 1.35 {
            ".scale-medium"
        } else {
            ""
        };
        let card_path =
            format!("window.mithshell-lock{density} contents box.island-surface.lock-card");
        let small = rem * 0.75;
        let base = rem * 0.8125;
        let label = |node: &str, content: &str, size, weight, color| {
            styles::label(&format!("{card_path} {node}"), content, size, weight, color)
        };
        let mut card = styles::apply(
            &card_path,
            rune::col()
                .items_center()
                .gap(rem * 0.75)
                .px(rem * 1.5)
                .py(rem * 1.5)
                .radius(rem)
                .max_w_full()
                .w(430. * scale)
                .fill(Rgba::parse(&palette.surface_container).into()),
        )
        .child(label(
            "label.eyebrow",
            "LOCKED",
            small,
            700.,
            colors.primary,
        ))
        .child(label(
            "label.hero-time",
            &self.clock.time,
            rem * 1.875,
            700.,
            colors.tertiary,
        ))
        .child(label(
            "label.hero-date",
            &self.clock.date,
            small,
            400.,
            colors.muted,
        ))
        .child(
            label("label.lock-user", self.clock.user, base, 400., colors.text)
                .max_w_full()
                .truncate(),
        );
        if let Some(info) = &presentation.system.info {
            let info = format!(
                "{} · {} · up {}",
                info.hostname,
                info.os_name,
                format_uptime(info.uptime_seconds)
            );
            card = card.child(
                label("label.lock-system-info", &info, small, 400., colors.muted)
                    .max_w_full()
                    .truncate(),
            );
        }
        let chip = |text: String| {
            let path = format!("{card_path} box.lock-context label.lock-info-chip");
            styles::apply(
                &path,
                rune::row()
                    .min_w(0.)
                    .shrink()
                    .px(rem * 0.5)
                    .py(rem * 0.25)
                    .radius(rem * 0.375)
                    .fill(colors.card.into()),
            )
            .child(
                rune::text(text)
                    .font(styles::font(&path, small))
                    .color(styles::foreground(&path, colors.muted).into())
                    .truncate(),
            )
        };
        let battery = presentation
            .system
            .battery
            .as_ref()
            .map(|battery| chip(format!("BAT {}% · {}", battery.percent, battery.status)));
        let weather = presentation.weather.as_ref().map(|weather| {
            chip(format!(
                "{}°C · {} · {}",
                weather.current_c, weather.description, weather.location
            ))
        });
        if battery.is_some() || weather.is_some() {
            let chips = rune::row().max_w_full().gap(rem * 0.5);
            card = card.child(
                styles::apply(&format!("{card_path} box.lock-context"), chips)
                    .children(battery)
                    .children(weather),
            );
        }
        let prompt = screen.attempt.as_ref().and_then(AuthAttempt::prompt);
        let prompt_text = prompt
            .map(|p| p.message.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(if prompt.is_some() {
                "Additional authentication required"
            } else {
                "Password or TOTP; Enter for a security key"
            });
        if prompt.is_some() {
            card = card.child(
                label("label.lock-status", prompt_text, base, 400., colors.text)
                    .max_w_full()
                    .wrap(),
            );
        }
        card = card.child(self.entry(screen, me, &card_path, prompt_text, colors, rem));
        if screen.caps {
            card = card.child(label(
                "label.lock-caps",
                "CAPS LOCK",
                small,
                400.,
                colors.tertiary,
            ));
        }
        let (status, color) = if screen.error {
            ("label.lock-status.error", colors.error)
        } else {
            ("label.lock-status", colors.muted)
        };
        card.child(
            label(status, &screen.message, base, 400., color)
                .max_w_full()
                .wrap(),
        )
        .child(self.power_row(screen, me, &card_path, colors, scale))
    }

    fn entry(
        &self,
        screen: &Screen,
        me: &Me<Self>,
        card_path: &str,
        prompt_text: &str,
        colors: Colors,
        rem: f32,
    ) -> El {
        let editable = screen.editable();
        let state = if !editable {
            ":disabled"
        } else if self.entry_focused {
            ":focus-within"
        } else {
            ""
        };
        let path = format!("{card_path} entry.password.lock-entry{state}");
        let shown = self.can_show_answer(screen);
        // Keep answers out of the accessibility tree, clipboard and text layout cache.
        let content = if screen.entry.is_empty() {
            rune::text(
                if screen
                    .attempt
                    .as_ref()
                    .is_some_and(|a| a.prompt().is_some())
                {
                    "Answer"
                } else {
                    prompt_text
                },
            )
            .truncate()
        } else if shown {
            rune::text(screen.entry.as_str()).secure().revealed(true)
        } else {
            rune::text("•".repeat(screen.entry.chars().count())).truncate()
        };
        let content = content
            .font(styles::font(&path, rem * 0.8125))
            .color(styles::foreground(&path, colors.text).into())
            .a11y_hidden();
        let border = if state == ":focus-within" {
            colors.primary
        } else {
            colors.outline
        };
        let field = rune::secret_input(&self.field, styles::font(&path, rem * 0.8125))
            .key(ENTRY)
            .label(prompt_text)
            .caret_color(rune::Color::TRANSPARENT)
            .caret_blink(false)
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .on_key_preview(me.on_key(Self::key))
            // Losing the focus, to another control or another surface, hides the answer.
            .on_focus_lost(me.on(|view, _| view.hide_peek()));
        let mut entry = rune::row()
            // Keyed like the power row, so a line that comes or goes above leaves it the same
            // element: a held button keeps its press, and a screen reader its place.
            .key("lock-answer")
            .w_full()
            .h(rem * 2.625)
            .px(rem * 0.75)
            .radius(rem * 0.75)
            .items_center()
            .border(1., border.into())
            .border_layout()
            .fill(colors.card.into());
        if !editable {
            entry = entry.opacity(0.55);
        }
        entry = styles::apply(&path, entry)
            .child(
                rune::row()
                    .grow(1.)
                    .shrink()
                    .min_w(0.)
                    .clip_x()
                    .child(content),
            )
            .child(field);
        if editable && screen.attempt.is_none() {
            let icon = format!("{path} image");
            let button = rune::row()
                .key(PEEK)
                .role("button")
                .label(if shown {
                    "Hide password"
                } else {
                    "Show password on this output"
                })
                .shortcut_hint("F2")
                // Assistive clients may not press it: they would read the answer off the screen.
                .a11y_actions(&[rune::a11y::Action::Focus])
                .cursor(rune::Cursor::Pointer)
                // A pointer press toggles without first blurring the field.
                .keyboard_focus_only()
                .preserve_focus_on_press(true)
                .focus_ring(1., 0., colors.primary.into())
                .px(rem * 0.5)
                .on_press(me.on(Self::toggle_peek))
                .child(styles::label(
                    &icon,
                    if shown { "Hide" } else { "Show" },
                    rem * 0.8125,
                    400.,
                    colors.primary,
                ));
            entry = entry.child(button);
        }
        entry
    }

    fn power_row(
        &self,
        screen: &Screen,
        me: &Me<Self>,
        card_path: &str,
        colors: Colors,
        scale: f32,
    ) -> El {
        let rem = 16. * scale;
        let row = format!("{card_path} box.lock-power-row");
        let enabled = screen.held() && !screen.sleeping && !screen.power_pending;
        let buttons = [
            (PowerAction::PowerOff, "Power off", Icon::Shutdown),
            (PowerAction::Suspend, "Suspend", Icon::Suspend),
            (PowerAction::Reboot, "Reboot", Icon::Reboot),
        ]
        .map(|(action, name, icon)| {
            let (danger, accent) = if action == PowerAction::Suspend {
                ("", colors.primary)
            } else {
                (".danger", colors.error)
            };
            let state = if enabled { "" } else { ":disabled" };
            let path = format!("{row} button.lock-power-button{danger}{state}");
            let content = format!("{path} box");
            let text = if enabled && self.hovered == Some(action) {
                styles::foreground(&format!("{path}:hover"), accent)
            } else {
                styles::foreground(&path, colors.text)
            };
            let button = kit::control(name, colors, rem)
                .key(name)
                .gap(rem * 0.25)
                .h(rem * 2.125)
                .focus_ring(1., 0., accent.into())
                .child(
                    styles::chrome(icon, &content, "", rem, accent)
                        .el()
                        .a11y_hidden(),
                )
                .child(styles::label(
                    &format!("{content} label"),
                    name,
                    rem * 0.75,
                    400.,
                    text,
                ));
            if enabled {
                styles::hover(&path, button)
                    .on_hover_change(me.on_with(move |view, over: bool, _| {
                        if over {
                            view.hovered = Some(action);
                        } else if view.hovered == Some(action) {
                            view.hovered = None;
                        }
                    }))
                    .on_press(me.on(move |view, _| view.screen.borrow_mut().power(action)))
            } else {
                styles::apply(&path, button.disabled(true).opacity(0.5))
            }
        });
        let buttons_row = rune::row().key("lock-power").gap(rem * 0.5);
        styles::apply(&row, buttons_row).children(buttons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cards_follow_shell_monitors_and_fall_back_after_unplug() {
        let mut shell = ShellConfig::default();
        let [first, second, unnamed] = [1, 2, 3].map(DisplayId::from_raw);
        let windows = [
            (first.clone(), Some("DP-1")),
            (second.clone(), Some("DP-2")),
            (unnamed.clone(), None),
        ];
        let all = HashSet::from([first.clone(), second.clone(), unnamed.clone()]);
        assert_eq!(card_windows(&shell, windows.iter().cloned()), all);
        shell.monitors = vec!["DP-1".into()];
        assert_eq!(
            card_windows(&shell, windows.iter().cloned()),
            HashSet::from([first.clone()])
        );
        assert_eq!(
            card_windows(&shell, windows.iter().skip(1).cloned()),
            HashSet::from([second.clone(), unnamed])
        );
        shell.monitors = vec!["DP-1".into(), "DP-2".into()];
        assert_eq!(
            card_windows(&shell, windows.iter().cloned()),
            HashSet::from([first, second])
        );
    }

    fn screen() -> (Screen, Rc<Cell<u32>>, Receiver<AuthRequest>) {
        let (auth, requests) = async_channel::bounded(1);
        let unlocks = Rc::new(Cell::new(0));
        let count = unlocks.clone();
        let presentation = Presentation::new(
            &AppConfig::default(),
            &crate::theme::generate(&Default::default()).unwrap(),
            &SystemSnapshot::default(),
            None,
        );
        let screen = Screen {
            id: 1,
            unlock: Box::new(move || count.set(count.get() + 1)),
            acquired: false,
            lost: false,
            sleeping: false,
            intent: LockIntent::Hold,
            exit_ticket: 0,
            exit_frames: None,
            exit_limit: None,
            windows: HashMap::new(),
            cards: HashSet::new(),
            motion: Fade::settled(1.),
            backdrops: Default::default(),
            authority: None,
            auth,
            attempt: None,
            entry: new_answer(),
            peek: None,
            overflowed: false,
            attempts: 0,
            message: String::new(),
            error: false,
            power_pending: false,
            caps: false,
            presentation,
        };
        (screen, unlocks, requests)
    }

    fn press(screen: &mut Screen, key: Key) {
        screen.edit(&key.into(), false, &DisplayId::from_raw(1));
    }

    #[test]
    fn only_the_current_grant_releases_a_held_lock() {
        let (mut screen, unlocks, requests) = screen();
        press(&mut screen, Key::Text("early".into()));
        press(&mut screen, Key::Enter);
        assert!(screen.entry.is_empty() && screen.attempt.is_none());

        let granted = |screen: &Screen, late| AuthEvent::Result {
            generation: screen.attempt.as_ref().unwrap().generation() - late,
            outcome: Outcome::Granted,
        };
        screen.acquired = true;
        press(&mut screen, Key::Text("answer".into()));
        press(&mut screen, Key::Enter);
        assert!(screen.entry.is_empty() && requests.try_recv().is_ok());
        // The worker is busy: nothing can be typed, let alone submitted, until it asks.
        press(&mut screen, Key::Text("x".into()));
        assert!(screen.entry.is_empty());

        screen.auth_event(granted(&screen, 1));
        screen.sleeping = true;
        screen.auth_event(granted(&screen, 0));
        assert_eq!(unlocks.get(), 0);
        screen.sleeping = false;
        screen.lost = true;
        screen.auth_event(granted(&screen, 0));
        assert_eq!(unlocks.get(), 0);
        screen.lost = false;
        let grant = granted(&screen, 0);
        screen.auth_event(grant);
        assert_eq!(unlocks.get(), 1);
        assert_eq!(screen.intent, LockIntent::Ending { relock: false });
    }

    #[test]
    fn an_answer_is_edited_in_one_allocation_and_never_truncated() {
        let (mut screen, _, requests) = screen();
        screen.acquired = true;
        let address = screen.entry.as_ptr();
        press(&mut screen, Key::Text("é1".into()));
        press(&mut screen, Key::Backspace);
        press(&mut screen, Key::Backspace);
        assert!(screen.entry.is_empty());
        for _ in 0..MAX_ANSWER {
            press(&mut screen, Key::Text("x".into()));
        }
        assert_eq!(screen.entry.len(), MAX_ANSWER);
        assert_eq!(screen.entry.as_ptr(), address);
        press(&mut screen, Key::Text("x".into()));
        assert!(screen.entry.is_empty() && screen.overflowed);
        press(&mut screen, Key::Enter);
        assert!(requests.is_empty());
        screen.retire();
        assert!(!screen.overflowed);
    }

    #[test]
    fn relock_reverses_the_fade_and_invalidates_the_exit() {
        let start = Instant::now();
        let duration = Duration::from_millis(280);
        let mut fade = Fade::settled(1.);
        let mut intent = LockIntent::Hold;
        assert!(intent.request_unlock(1));
        fade.toward(0., start, duration);
        let middle = start + duration / 2;
        let (opacity, _) = fade.sample(middle);
        assert!(opacity > 0. && opacity < 1.);
        intent.request_lock();
        fade.toward(1., middle, duration);
        assert_eq!(fade.sample(middle).0, opacity);
        assert_eq!(fade.sample(middle + duration), (1., false));
        assert!(!intent.finish_exit(1, true));

        assert!(intent.request_unlock(2));
        assert!(intent.finish_exit(2, true));
        intent.request_lock();
        assert!(intent.relock_after_release(None));
    }
}
