//! Compositor-enforced session lock, compiled only with the typed Wayland backend.
mod backdrop;
mod recovery;

use std::{
    collections::{HashMap, HashSet},
    os::fd::AsFd as _,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use async_channel::{Receiver, Sender};
use gpui::{
    App, Context, DisplayId, Entity, FocusHandle, FontWeight, IntoElement, KeyDownEvent,
    ModifiersChangedEvent, Render, RenderImage, Rgba, Role, Task, TextAlign, TextRun, Window,
    WindowHandle, WindowId, WindowOptions, canvas, div, point,
    prelude::*,
    px, rems, rgb,
    session_lock::{CaptureRequest, Event, SessionLock},
};
use serde_json::{Value, json};
use zeroize::Zeroize;

use super::{icons::Icon, styles};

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
    active: Option<Entity<Screen>>,
    capturing: Option<(CaptureRequest, Task<()>)>,
    pending_backdrops: backdrop::Backdrops,
    surfaces_ready: bool,
    windows: HashMap<DisplayId, WindowHandle<Screen>>,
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
    action_gate: std::sync::Arc<crate::tarragon::ActionGate>,
    recovery: Option<recovery::RecoveryIntent>,
    claim: Option<std::fs::File>,
    presentation: Presentation,
}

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

impl Locker {
    /// Call only when global services are enabled. The PAM service is resolved once at startup.
    pub(super) fn start(config: &AppConfig, palette: &Palette, cx: &mut App) -> Entity<Self> {
        let (tx, auth_events) = async_channel::unbounded();
        let auth =
            lock::start_authenticator(lock::service_name(config.lock.pam_service.as_deref()), tx);
        let (tx, logind_events) = async_channel::unbounded();
        let unlock_target = UnlockTarget::default();
        let recovery = cx
            .session_lock_socket()
            .and_then(recovery::RecoveryIntent::for_transport);
        let error = match recovery
            .as_ref()
            .map_err(|e| format!("{e:#}"))
            .and_then(|intent| intent.pending().map_err(|e| format!("{e:#}")))
        {
            Ok(false) => None,
            Ok(true) => Some("previous lock may still be active; request lock to recover".into()),
            Err(error) => Some(format!("cannot verify lock restart state: {error}")),
        };
        let authority_error = cx
            .session_lock_socket()
            .and_then(|socket| unlock_target.bind_wayland_socket(socket.as_fd()))
            .err()
            .map(|e| format!("{e:#}"));
        let (logind, _) = logind::start_listener(tx, unlock_target.clone());
        let action_gate = cx.global::<super::LauncherActions>().0.clone();
        action_gate.set_locked(error.is_some());
        let locker = cx.new(|cx: &mut Context<Self>| {
            cx.spawn(async move |this, cx| {
                while let Ok(event) = auth_events.recv().await {
                    if this
                        .update(cx, |locker, cx| {
                            if let Some(active) = &locker.active {
                                active.update(cx, |s, cx| s.auth_event(event, cx));
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
            cx.spawn(async move |this, cx| {
                while let Ok(event) = logind_events.recv().await {
                    if this
                        .update(cx, |locker, cx| locker.logind_event(event, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
            Self {
                active: None,
                capturing: None,
                pending_backdrops: backdrop::Backdrops::default(),
                surfaces_ready: false,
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
                action_gate,
                recovery: recovery.ok(),
                claim: None,
                presentation: Presentation::new(config, palette, &SystemSnapshot::default(), None),
            }
        });
        let weak = locker.downgrade();
        cx.observe_displays(move |_, cx| {
            let _ = weak.update(cx, |locker, cx| locker.outputs(cx));
        })
        .detach();
        locker
    }

    pub(super) fn set_presentation(&mut self, presentation: Presentation, cx: &mut App) {
        self.presentation = presentation;
        if let Some(active) = &self.active {
            active.update(cx, |screen, cx| {
                screen.presentation = self.presentation.clone();
                cx.notify();
            });
        }
    }

    pub(super) fn blocks_actions(&self) -> bool {
        self.active.is_some()
            || self.capturing.is_some()
            || self.sleep.is_some()
            || self.error.is_some()
    }

    /// The receiver resolves successfully only after this compositor acknowledged protection.
    pub(super) fn request_lock(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Receiver<Result<(), String>>> {
        let (tx, rx) = async_channel::bounded(1);
        if let Some(active) = &self.active {
            ensure!(
                !active.read(cx).lost,
                "lock authority lost; compositor recovery required"
            );
            self.unlock_target.renew();
            active.update(cx, |s, cx| s.hold(self.sleep.is_some(), cx));
            if active.read(cx).held() {
                let _ = tx.try_send(Ok(()));
                self.acknowledge_sleep();
                return Ok(rx);
            }
        } else if self.capturing.is_none() || self.sleep.is_some() {
            self.start_request(cx).inspect_err(|e| {
                self.error = Some(e.to_string());
                cx.notify();
            })?;
        }
        self.waiters.retain(|waiter| !waiter.is_closed());
        self.waiters.push(tx);
        Ok(rx)
    }

    fn start_request(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let deadline = Instant::now() + backdrop::CAPTURE_BUDGET;
        // Claim and arm before capture so a restart takes the recovery path.
        let capture = self.sleep.is_none()
            && self.error.is_none()
            && self.presentation.backdrop.blur_downscale != 0;
        let recovering = self.claim_and_arm()?;
        if capture && !recovering && Instant::now() < deadline {
            let (tx, rx) = async_channel::bounded(1);
            if let Some(request) = cx.capture_lock_outputs(
                deadline,
                Box::new(move |images| {
                    let _ = tx.try_send(images);
                }),
            ) {
                let settings = self.presentation.backdrop.clone();
                let executor = cx.background_executor().clone();
                let task = cx.spawn(async move |this, cx| {
                    let images = backdrop::prepare(rx, settings, executor, deadline).await;
                    let _ = this.update(cx, |locker, cx| {
                        let images = if locker
                            .capturing
                            .as_ref()
                            .is_some_and(|(request, _)| request.is_current())
                        {
                            backdrop::before_deadline(images, Instant::now(), deadline)
                        } else {
                            backdrop::Backdrops::default()
                        };
                        if let Err(error) = locker.begin(images, cx) {
                            let message = error.to_string();
                            locker.error = Some(message.clone());
                            locker.reply(Err(message));
                            cx.notify();
                        }
                    });
                });
                self.capturing = Some((request, task));
                cx.notify();
                return Ok(());
            }
        }
        self.begin(backdrop::Backdrops::default(), cx)
    }

    fn claim_and_arm(&mut self) -> Result<bool> {
        self.action_gate.set_locked(true);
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

    fn begin(&mut self, images: backdrop::Backdrops, cx: &mut Context<Self>) -> Result<()> {
        // Cancel the auxiliary connection before requesting the primary lock.
        self.capturing.take();
        let (tx, events) = async_channel::unbounded();
        let native = cx
            .request_session_lock(Box::new(move |event| {
                let _ = tx.try_send(event);
            }))
            .inspect_err(|_| {
                self.claim.take();
            })?;
        self.unlock_target.begin();
        let visible =
            images.len() == 0 && (self.presentation.animation.is_zero() || cx.reduce_motion());
        self.pending_backdrops = images;
        let active = cx.new(|cx| Screen {
            native,
            acquired: false,
            lost: false,
            sleeping: self.sleep.is_some(),
            focus: cx.focus_handle(),
            intent: LockIntent::Hold,
            exit_ticket: 0,
            exit_frames: None,
            windows: HashSet::new(),
            cards: HashSet::new(),
            motion: Fade::settled(f32::from(visible)),
            backdrops: backdrop::Backdrops::default(),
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
            caps: None,
            presentation: self.presentation.clone(),
        });
        let id = active.entity_id();
        let clock = active.downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if clock.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        self.active = Some(active);
        self.surfaces_ready = false;
        self.error = None;
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this
                    .update(cx, |locker, cx| {
                        if locker.active.as_ref().is_some_and(|s| s.entity_id() == id) {
                            locker.wire(event, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
                if matches!(event, Event::Released | Event::Denied | Event::Lost) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
        Ok(())
    }

    fn outputs(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active.clone() else {
            return;
        };
        let displays = cx.displays();
        self.pending_backdrops.retain_live(&displays, cx);
        active.update(cx, |screen, cx| screen.backdrops.retain_live(&displays, cx));
        if !self.surfaces_ready
            || active.read(cx).lost
            || matches!(active.read(cx).intent, LockIntent::Ending { .. })
        {
            return;
        }
        self.error = None;
        self.windows.retain(|id, handle| {
            if displays.iter().any(|display| display.id() == *id) {
                return true;
            }
            let _ = handle.update(cx, |screen, w, cx| {
                let id = w.window_handle().window_id();
                screen.windows.remove(&id);
                screen.exit_frame(id, screen.exit_ticket, cx);
                w.remove_window();
            });
            false
        });
        // Never filter by configured shell monitors, names, focus or Hyprland IPC.
        for display in &displays {
            let id = display.id();
            if self.windows.contains_key(&id) {
                continue;
            }
            let options = WindowOptions {
                kind: active.read(cx).native.surface_kind(),
                display_id: Some(id),
                inactive_frame_interval: None,
                titlebar: None,
                ..Default::default()
            };
            match cx.open_window(options, |window, cx| {
                active.update(cx, |screen, cx| {
                    let id = window.window_handle().window_id();
                    screen.windows.insert(id);
                    if let Some(frames) = &mut screen.exit_frames {
                        frames.insert(id);
                    }
                    window.focus(&screen.focus, cx);
                    let field = screen.focus.clone();
                    cx.on_blur(&field, window, |screen, w, cx| {
                        screen.hide_peek(w);
                        cx.notify();
                    })
                    .detach();
                    cx.observe_window_activation(window, |screen, w, cx| {
                        if !w.is_window_active() {
                            screen.hide_peek(w);
                        }
                        cx.notify();
                    })
                    .detach();
                });
                active.clone()
            }) {
                Ok(handle) => {
                    self.windows.insert(id, handle);
                }
                Err(error) => {
                    // The compositor must keep an output without a usable lock surface blank.
                    self.error = Some(format!("cannot open lock surface: {error:#}"));
                }
            }
        }
        // Select cards only after opening the protective surface on every output.
        let cards = card_windows(
            &self.presentation.shell,
            displays.iter().filter_map(|display| {
                let handle = self.windows.get(&display.id())?;
                Some((handle.window_id(), display.connector_name()))
            }),
        );
        active.update(cx, |screen, cx| {
            screen.cards = cards;
            cx.notify();
        });
        cx.notify();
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

    fn wire(&mut self, event: Event, cx: &mut Context<Self>) {
        let Some(active) = self.active.clone() else {
            return;
        };
        match event {
            Event::ReadyForSurfaces => {
                let images = self.pending_backdrops.take_for_surfaces(event);
                active.update(cx, |s, _| s.backdrops = images);
                self.surfaces_ready = true;
                self.outputs(cx);
            }
            Event::Locked => {
                active.update(cx, |s, cx| {
                    s.acquired = true;
                    if s.intent == LockIntent::Hold {
                        s.fade_to(1., cx);
                    }
                    if let LockIntent::Exit {
                        ticket,
                        ready: true,
                    } = s.intent
                    {
                        s.finish_exit(ticket, cx);
                    }
                    cx.notify();
                });
                self.hint(true);
                if active.read(cx).held() {
                    self.acknowledge_sleep();
                    self.reply(Ok(()));
                } else {
                    self.reply(Err("lock request was superseded by an unlock".into()));
                }
            }
            Event::Lost => {
                self.pending_backdrops.take_for_surfaces(event);
                self.unlock_target.renew();
                active.update(cx, |s, cx| s.lose(cx));
                let error = "lost compositor lock authority; recovery required".to_owned();
                self.error = Some(error.clone());
                self.reply(Err(error));
            }
            Event::Released | Event::Denied => {
                self.pending_backdrops.take_for_surfaces(event);
                let relock = active.read(cx).intent.relock_after_release(None);
                if event == Event::Released && !relock && self.sleep.is_none() {
                    self.hint(false);
                }
                self.unlock_target.clear();
                active.update(cx, |s, cx| {
                    s.retire(cx);
                    s.backdrops.clear(cx);
                });
                for (_, handle) in self.windows.drain() {
                    let _ = handle.update(cx, |_, w, _| w.remove_window());
                }
                self.active.take();
                if event == Event::Denied {
                    self.claim.take();
                    let error = "the compositor denied the lock request".to_owned();
                    self.error = Some(error.clone());
                    self.reply(Err(error));
                } else {
                    self.error = None;
                    if relock || self.sleep.is_some() {
                        if let Err(error) = self.begin(backdrop::Backdrops::default(), cx) {
                            self.error = Some(error.to_string());
                            self.reply(Err(error.to_string()));
                        }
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
            }
        }
        self.action_gate.set_locked(self.blocks_actions());
        cx.notify();
    }

    fn logind_event(&mut self, event: LogindEvent, cx: &mut Context<Self>) {
        match event {
            LogindEvent::LockRequested => {
                let _ = self.request_lock(cx);
            }
            LogindEvent::UnlockRequested(authority) => {
                if let Some(active) = &self.active
                    && authority.is_current()
                    && self.sleep.is_none()
                {
                    active.update(cx, |s, cx| s.begin_exit(Some(authority), cx));
                }
            }
            LogindEvent::PreparingForSleep(delay) => {
                self.sleep = Some(delay);
                let _ = self.request_lock(cx);
            }
            LogindEvent::Resumed => {
                self.sleep = None;
                let _ = self.request_lock(cx);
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
                    let _ = self.request_lock(cx);
                }
                // Unknown is not unlocked. Don't publish a false hint at daemon startup or on loss.
                if self
                    .active
                    .as_ref()
                    .is_some_and(|s| s.read(cx).acquired && !s.read(cx).lost)
                {
                    self.hint(true);
                }
            }
            LogindEvent::Unavailable { message } => {
                self.logind_session = None;
                self.logind_error = Some(message);
            }
        }
        cx.notify();
    }

    pub(super) fn status(&self, cx: &App) -> serde_json::Map<String, Value> {
        let lock = self.active.as_ref().map(|session| {
            let s = session.read(cx);
            let mut outputs: Vec<_> = self
                .windows
                .keys()
                .map(|id| {
                    cx.find_display(*id)
                        .and_then(|d| d.connector_name().map(str::to_owned))
                        .unwrap_or_else(|| format!("wl_output@{}", u64::from(*id)))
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
            .map_or(0, |screen| screen.read(cx).backdrops.len());
        let Value::Object(status) = json!({"lock_supported":cx.supports_session_lock(), "lock":lock, "lock_error":self.error, "lock_blocked":self.blocks_actions(), "lock_backdrop_outputs": backdrop_outputs,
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

struct Screen {
    native: Rc<dyn SessionLock>,
    acquired: bool,
    lost: bool,
    sleeping: bool,
    focus: FocusHandle,
    intent: LockIntent,
    exit_ticket: u64,
    exit_frames: Option<HashSet<WindowId>>,
    windows: HashSet<WindowId>,
    cards: HashSet<WindowId>,
    motion: Fade,
    backdrops: backdrop::Backdrops,
    authority: Option<TrustedUnlock>,
    auth: Sender<AuthRequest>,
    attempt: Option<AuthAttempt>,
    entry: AuthAnswer,
    peek: Option<WindowId>,
    overflowed: bool,
    attempts: u32,
    message: String,
    error: bool,
    power_pending: bool,
    /// Last caps-lock state from a modifier event; the event only reaches the
    /// keyboard-focused surface, so windows' own state can be stale.
    caps: Option<bool>,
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
    fn fade_to(&mut self, to: f32, cx: &App) {
        let duration = if cx.reduce_motion() {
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
    fn retire(&mut self, cx: &mut Context<Self>) {
        self.attempt.take();
        self.entry.zeroize();
        self.peek = None;
        self.overflowed = false;
        self.authority.take();
        self.message.clear();
        self.error = false;
        cx.notify();
    }
    fn lose(&mut self, cx: &mut Context<Self>) {
        self.lost = true;
        self.exit_frames.take();
        self.backdrops.clear(cx);
        self.retire(cx);
        self.message = "Lock authority lost; use session recovery".to_owned();
    }
    fn hold(&mut self, sleeping: bool, cx: &mut Context<Self>) {
        let was_exiting = matches!(self.intent, LockIntent::Exit { .. });
        self.intent.request_lock();
        self.exit_frames.take();
        if was_exiting && self.acquired {
            self.fade_to(1., cx);
        }
        self.sleeping = sleeping;
        self.retire(cx);
    }
    fn submit(&mut self, cx: &mut Context<Self>) {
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
        cx.notify();
    }
    fn auth_event(&mut self, event: AuthEvent, cx: &mut Context<Self>) {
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
            } => self.begin_exit(None, cx),
            AuthEvent::Result { outcome, .. } => {
                self.retire(cx);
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
        cx.notify();
    }
    fn begin_exit(&mut self, authority: Option<TrustedUnlock>, cx: &mut Context<Self>) {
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
        self.retire(cx);
        self.authority = authority;
        self.exit_ticket = ticket;
        self.fade_to(0., cx);
        let duration = self.motion.profile.duration;
        if self.windows.is_empty() || (duration.is_zero() && self.backdrops.len() == 0) {
            self.finish_exit(ticket, cx);
        } else {
            self.exit_frames = Some(self.windows.clone());
            // A disabled or failed output may never deliver another frame.
            // Bound the visual wait; only the existing grant can release.
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(duration + Duration::from_millis(100))
                    .await;
                let _ = this.update(cx, |s, cx| s.complete_exit_visual(ticket, cx));
            })
            .detach();
            cx.notify();
        }
    }
    fn exit_frame(&mut self, id: WindowId, ticket: u64, cx: &mut Context<Self>) {
        if self.exit_ticket == ticket
            && let Some(frames) = &mut self.exit_frames
        {
            frames.remove(&id);
            if frames.is_empty() {
                self.complete_exit_visual(ticket, cx);
            }
        }
    }

    fn complete_exit_visual(&mut self, ticket: u64, cx: &mut Context<Self>) {
        if self.exit_ticket == ticket && self.exit_frames.take().is_some() {
            self.finish_exit(ticket, cx);
        }
    }

    fn finish_exit(&mut self, ticket: u64, cx: &mut Context<Self>) {
        if self.lost || self.sleeping || self.exit_ticket != ticket {
            return;
        }
        if self.authority.as_ref().is_some_and(|a| !a.is_current()) {
            self.hold(false, cx);
        } else if !self.acquired {
            self.intent.finish_exit(ticket, false);
        } else if let Some(grant) = self.authority.take() {
            cx.spawn(async move |this, cx| {
                let grant = grant.revalidate().await;
                let _ = this.update(cx, |s, cx| {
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
                        s.release(ticket, cx);
                    } else {
                        s.hold(false, cx);
                    }
                });
            })
            .detach();
            self.intent = LockIntent::Exit {
                ticket,
                ready: true,
            };
        } else {
            self.release(ticket, cx);
        }
    }

    fn release(&mut self, ticket: u64, cx: &mut Context<Self>) {
        if self.intent.finish_exit(ticket, self.acquired) && self.native.unlock().is_err() {
            self.lose(cx);
        }
        cx.notify();
    }
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if !self.held() || self.sleeping {
            return;
        }
        let key = &event.keystroke;
        if key.key == "tab" {
            self.peek = None;
            if key.modifiers.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
        } else if key.key == "escape" && self.held() {
            self.retire(cx);
            window.focus(&self.focus, cx);
        } else if self.focus.is_focused(window) && self.editable() && !self.overflowed {
            match key.key.as_str() {
                "f2" if !event.is_held && !key.modifiers.modified() => self.toggle_peek(window, cx),
                "enter" if !event.is_held => self.submit(cx),
                "backspace" => {
                    if let Some((offset, _)) = self.entry.char_indices().next_back() {
                        self.entry[offset..].zeroize();
                        self.entry.truncate(offset);
                    }
                }
                _ if !key.modifiers.control && !key.modifiers.platform => {
                    if let Some(text) = &key.key_char
                        && !text.chars().any(char::is_control)
                    {
                        if self.entry.len() + text.len() > MAX_ANSWER {
                            self.retire(cx);
                            self.overflowed = true;
                            self.error = true;
                            self.message = "Answer too long; press Escape to start again".into();
                        } else {
                            self.entry.push_str(text);
                            // Echo follows local typing; refocusing alone must not reveal a draft.
                            if window.is_window_active()
                                && self
                                    .attempt
                                    .as_ref()
                                    .and_then(AuthAttempt::prompt)
                                    .is_some_and(|prompt| prompt.echo)
                            {
                                self.peek = Some(window.window_handle().window_id());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        cx.notify();
    }

    fn toggle_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active() && self.editable() && self.attempt.is_none() {
            let id = window.window_handle().window_id();
            self.peek = (self.peek != Some(id)).then_some(id);
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn hide_peek(&mut self, window: &Window) {
        if self.peek == Some(window.window_handle().window_id()) {
            self.peek = None;
        }
    }

    // Keep answers out of the accessibility tree, clipboard and text layout cache.
    fn paint_answer(&self, bounds: gpui::Bounds<gpui::Pixels>, w: &mut Window, cx: &mut App) {
        if !self.can_show_answer(w) || self.entry.is_empty() {
            return;
        }
        let style = w.text_style();
        let size = style.font_size.to_pixels(w.rem_size());
        let run = TextRun {
            len: self.entry.len(),
            font: style.font(),
            color: style.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = w
            .text_system()
            .shape_private_line(self.entry.as_str(), size, &run);
        w.with_content_mask(Some(gpui::ContentMask { bounds }), |w| {
            let _ = line.paint(
                point(bounds.left(), bounds.top()),
                bounds.size.height,
                TextAlign::Left,
                None,
                w,
                cx,
            );
        });
    }

    fn can_show_answer(&self, w: &Window) -> bool {
        self.editable()
            && w.is_window_active()
            && self.focus.is_focused(w)
            && self.peek == Some(w.window_handle().window_id())
    }
    fn power(&mut self, action: PowerAction, cx: &mut Context<Self>) {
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
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { system::request_power(action) })
                .await;
            let _ = this.update(cx, |s, cx| {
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
                cx.notify();
            });
        })
        .detach();
    }
}

/// Keep the prompt reachable if all configured monitors disappear or fail to open.
fn card_windows<'a>(
    shell: &ShellConfig,
    windows: impl Iterator<Item = (WindowId, Option<&'a str>)>,
) -> HashSet<WindowId> {
    let (selected, others): (Vec<_>, Vec<_>) =
        windows.partition(|(_, name)| shell.shows_on(name.unwrap_or_default()));
    let visible = if selected.is_empty() {
        others
    } else {
        selected
    };
    visible.into_iter().map(|(id, _)| id).collect()
}

impl Render for Screen {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let window_id = w.window_handle().window_id();
        let backdrop = self.backdrops.get(w.lock_capture_output());
        let submitted = w.submitted_frames();
        let first_capture_frame = backdrop.is_some() && submitted == 0;
        let (amount, moving) = if self.lost {
            (1., false)
        } else if first_capture_frame {
            (0., self.acquired && self.intent == LockIntent::Hold)
        } else if cx.reduce_motion() {
            (self.motion.to, false)
        } else {
            self.motion.sample(Instant::now())
        };
        if moving {
            w.on_next_frame(|w, _| w.refresh());
        } else if self
            .exit_frames
            .as_ref()
            .is_some_and(|frames| frames.contains(&window_id))
        {
            // A retry tick can run without a successful buffer submission.
            let ticket = self.exit_ticket;
            cx.on_next_frame(w, move |s, w, cx| {
                if w.submitted_frames() > submitted {
                    s.exit_frame(window_id, ticket, cx);
                } else if s.exit_ticket == ticket && s.exit_frames.is_some() {
                    cx.notify();
                }
            });
        }
        let root = div()
            .id("lock")
            .size_full()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(0))
            .on_key_down(cx.listener(Self::key))
            .on_modifiers_changed(cx.listener(|s, e: &ModifiersChangedEvent, _, cx| {
                s.caps = Some(e.capslock.on);
                cx.notify();
            }))
            .when_some(backdrop, |root, backdrop| {
                root.child(backdrop_texture(backdrop.sharp.clone(), 1.))
                    .when_some(
                        backdrop.blurred.clone().filter(|_| amount > 0.),
                        |root, blurred| root.child(backdrop_texture(blurred, amount)),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .bg(rgb(0).opacity(backdrop.dim * amount)),
                    )
            });
        if !self.cards.contains(&window_id) {
            // Keyboard focus can land on a backdrop. Route it to the shared entry.
            if !self.focus.is_focused(w) {
                w.focus(&self.focus, cx);
            }
            return root.track_focus(&self.focus);
        }
        let presentation = &self.presentation;
        let palette = &presentation.palette;
        let color = |text: &str| Rgba::try_from(text).unwrap_or_else(|_| rgb(0));
        let primary = color(&palette.primary);
        let muted = color(&palette.on_surface_variant);
        let display = w.display(cx);
        let monitor = display
            .as_ref()
            .and_then(|d| d.connector_name())
            .unwrap_or_default();
        let scale = presentation
            .shell
            .scale_for(monitor, w.viewport_size().width.into());
        w.set_rem_size(px(16. * scale));
        let density = if scale >= 1.6 {
            ".scale-large"
        } else if scale >= 1.35 {
            ".scale-medium"
        } else {
            ""
        };
        let card_path =
            format!("window.mithshell-lock{density} contents box.island-surface.lock-card");
        let entry_path = format!("{card_path} entry.password.lock-entry");
        let entry_state = if !self.editable() {
            ":disabled"
        } else if self.focus.contains_focused(w, cx) {
            ":focus-within"
        } else {
            ""
        };
        let prompt = self.attempt.as_ref().and_then(AuthAttempt::prompt);
        let prompt_text = prompt
            .map(|p| p.message.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(if prompt.is_some() {
                "Additional authentication required"
            } else {
                "Password or TOTP; Enter for a security key"
            });
        let peek = self.attempt.is_none() && self.can_show_answer(w);
        let input_focus = self.focus.clone();
        let field = if !self.entry.is_empty() && self.can_show_answer(w) {
            let weak = cx.weak_entity();
            canvas(
                |_, _, _| (),
                move |bounds, _, w, cx| {
                    let _ = weak.update(cx, |s, cx| s.paint_answer(bounds, w, cx));
                },
            )
            .flex_1()
            .h_full()
            .into_any_element()
        } else {
            let shown = if self.entry.is_empty() {
                if prompt.is_some() {
                    "Answer"
                } else {
                    prompt_text
                }
                .to_owned()
            } else {
                "•".repeat(self.entry.chars().count())
            };
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(shown)
                .into_any_element()
        };
        let now = glib::DateTime::now_local().ok();
        let time = |format| {
            now.as_ref()
                .and_then(|t| t.format(format).ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        let mut buttons = div().flex().gap_2();
        let enabled = self.held() && !self.sleeping && !self.power_pending;
        for (action, label, icon) in [
            (PowerAction::PowerOff, "Power off", Icon::Shutdown),
            (PowerAction::Suspend, "Suspend", Icon::Suspend),
            (PowerAction::Reboot, "Reboot", Icon::Reboot),
        ] {
            let (danger, accent) = if action == PowerAction::Suspend {
                ("", primary)
            } else {
                (".danger", color(&palette.error))
            };
            let state = if enabled { "" } else { ":disabled" };
            let path =
                format!("{card_path} box.lock-power-row button.lock-power-button{danger}{state}");
            let content_path = format!("{path} box");
            let icon = styles::chrome(cx, icon, &content_path, "", px(16. * scale), accent);
            buttons = buttons.child(
                div()
                    .id(label)
                    .role(Role::Button)
                    .aria_label(label)
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .h(rems(2.125))
                    .rounded_md()
                    .text_size(rems(0.75))
                    .bg(color(&palette.surface_container_high))
                    .child(icon)
                    .child(styles::apply(
                        cx,
                        &format!("{content_path} label"),
                        div().child(label),
                    ))
                    .when(enabled, |d| {
                        let view = cx.weak_entity();
                        d.focusable()
                            .tab_stop(true)
                            .cursor_pointer()
                            .hover(|d| {
                                styles::apply(cx, &format!("{path}:hover"), d.text_color(accent))
                            })
                            .active(|d| styles::apply(cx, &format!("{path}:hover:active"), d))
                            .focus_visible(|d| {
                                styles::apply(
                                    cx,
                                    &format!("{path}:focus-visible"),
                                    d.text_color(accent).border_1().border_color(accent),
                                )
                            })
                            .on_click(cx.listener(move |s, _, _, cx| s.power(action, cx)))
                            .on_a11y_action(gpui::AccessibleAction::Click, move |_, _, cx| {
                                let _ = view.update(cx, |s, cx| s.power(action, cx));
                            })
                    })
                    .when(!enabled, |d| d.opacity(0.5))
                    .map(|d| styles::apply(cx, &path, d)),
            );
        }
        let styled = |node, element| styles::apply(cx, &format!("{card_path} {node}"), element);
        let mut card = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .p_6()
            .rounded_2xl()
            .max_w_full()
            .overflow_hidden()
            .w(px(430. * scale))
            .bg(color(&palette.surface_container))
            .text_color(color(&palette.on_surface))
            .text_size(rems(0.8125))
            .map(|d| styles::apply(cx, &card_path, d))
            .child(styled(
                "label.eyebrow",
                div()
                    .text_xs()
                    .text_color(primary)
                    .font_weight(FontWeight::BOLD)
                    .child("LOCKED"),
            ))
            .child(styled(
                "label.hero-time",
                div()
                    .font_family("monospace")
                    .font_weight(FontWeight::BOLD)
                    .text_size(rems(1.875))
                    .text_color(color(&palette.tertiary))
                    .child(time("%H:%M")),
            ))
            .child(styled(
                "label.hero-date",
                div().text_xs().text_color(muted).child(time("%A, %e %B")),
            ))
            .child(styled(
                "label.lock-user",
                div().max_w_full().truncate().child(lock::user_label()),
            ));
        if let Some(info) = &presentation.system.info {
            card = card.child(styled(
                "label.lock-system-info",
                div()
                    .max_w_full()
                    .truncate()
                    .text_xs()
                    .text_color(muted)
                    .child(format!(
                        "{} · {} · up {}",
                        info.hostname,
                        info.os_name,
                        format_uptime(info.uptime_seconds)
                    )),
            ));
        }
        let mut chips = div().flex().max_w_full().gap_2();
        let chip = |text: String| {
            styled(
                "box.lock-context label.lock-info-chip",
                div()
                    .min_w_0()
                    .truncate()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .rounded_md()
                    .text_color(muted)
                    .bg(color(&palette.surface_container_low))
                    .child(text),
            )
        };
        if let Some(battery) = &presentation.system.battery {
            chips = chips.child(chip(format!(
                "BAT {}% · {}",
                battery.percent, battery.status
            )));
        }
        if let Some(weather) = &presentation.weather {
            chips = chips.child(chip(format!(
                "{}°C · {} · {}",
                weather.current_c, weather.description, weather.location
            )));
        }
        let mut card = card
            .when(
                presentation.system.battery.is_some() || presentation.weather.is_some(),
                |c| c.child(styled("box.lock-context", chips)),
            )
            .when(prompt.is_some(), |c| {
                c.child(styled(
                    "label.lock-status",
                    div().child(prompt_text.to_owned()),
                ))
            })
            .child(
                div()
                    .id("lock-entry")
                    .track_focus(&self.focus)
                    .tab_stop(true)
                    .role(Role::PasswordInput)
                    .aria_label(prompt_text.to_owned())
                    .w_full()
                    .h(rems(2.625))
                    .px_3()
                    .rounded_xl()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .border_1()
                    .border_color(color(&palette.outline_variant))
                    .when(entry_state == ":focus-within", |d| d.border_color(primary))
                    .bg(color(&palette.surface_container_low))
                    .when(!self.editable(), |d| d.opacity(0.55))
                    .map(|d| styles::apply(cx, &format!("{entry_path}{entry_state}"), d))
                    .on_click(cx.listener(|s, _, w, cx| w.focus(&s.focus, cx)))
                    .on_a11y_action(gpui::AccessibleAction::Click, move |_, w, cx| {
                        w.focus(&input_focus, cx);
                    })
                    .child(field)
                    .when(self.editable() && self.attempt.is_none(), |d| {
                        d.child(
                            div()
                                .id("peek-password")
                                .role(Role::Button)
                                .aria_label(if peek {
                                    "Hide password"
                                } else {
                                    "Show password on this output"
                                })
                                .aria_keyshortcuts("F2")
                                .a11y_synthetic_children(|tree| {
                                    tree.parent_node()
                                        .remove_action(gpui::AccessibleAction::Click);
                                })
                                .focusable()
                                .tab_stop(true)
                                .cursor_pointer()
                                // A pointer click toggles without first blurring the field.
                                .on_mouse_down(gpui::MouseButton::Left, |_, w, _| {
                                    w.prevent_default()
                                })
                                .focus_visible(move |s| s.border_1().border_color(primary))
                                .px_2()
                                .text_color(primary)
                                .map(|d| {
                                    styles::apply(
                                        cx,
                                        &format!("{entry_path}{entry_state} image"),
                                        d,
                                    )
                                })
                                .child(if peek { "Hide" } else { "Show" })
                                .on_click(cx.listener(|s, _, w, cx| {
                                    cx.stop_propagation();
                                    s.toggle_peek(w, cx);
                                })),
                        )
                    }),
            )
            .when(self.caps.unwrap_or_else(|| w.capslock().on), |c| {
                c.child(styled(
                    "label.lock-caps",
                    div()
                        .text_xs()
                        .text_color(color(&palette.tertiary))
                        .child("CAPS LOCK"),
                ))
            })
            .child(styled(
                if self.error {
                    "label.lock-status.error"
                } else {
                    "label.lock-status"
                },
                div()
                    .text_color(color(if self.error {
                        &palette.error
                    } else {
                        &palette.on_surface_variant
                    }))
                    .child(self.message.clone()),
            ))
            .child(styled("box.lock-power-row", buttons));
        let opacity = card.style().opacity.unwrap_or(1.);
        root.child(card.opacity(opacity * amount))
    }
}

fn backdrop_texture(image: std::sync::Arc<RenderImage>, opacity: f32) -> impl IntoElement {
    div().absolute().inset_0().opacity(opacity).child(
        canvas(
            |_, _, _| (),
            move |bounds, _, w, _| {
                // The root stays opaque even if the image cannot be uploaded.
                let _ = w.paint_image(bounds, bounds, Default::default(), image, 0, false);
            },
        )
        .size_full(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_follow_shell_monitors_and_fall_back_after_unplug() {
        let mut shell = ShellConfig::default();
        let first = WindowId::from(1u64);
        let second = WindowId::from(2u64);
        let unnamed = WindowId::from(3u64);
        let windows = [
            (first, Some("DP-1")),
            (second, Some("DP-2")),
            (unnamed, None),
        ];
        let all = HashSet::from([first, second, unnamed]);
        assert_eq!(card_windows(&shell, windows.into_iter()), all);
        shell.monitors = vec!["DP-1".into()];
        assert_eq!(
            card_windows(&shell, windows.into_iter()),
            HashSet::from([first])
        );
        assert_eq!(
            card_windows(&shell, windows.into_iter().skip(1)),
            HashSet::from([second, unnamed])
        );
        shell.monitors = vec!["DP-1".into(), "DP-2".into()];
        assert_eq!(
            card_windows(&shell, windows.into_iter()),
            HashSet::from([first, second])
        );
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
