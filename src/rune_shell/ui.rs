//! The UI thread: the shell, its model, its surfaces, and work handed to and from other threads.
//!
//! Views never touch the shell or another surface while an event or a frame borrows them. They
//! queue work with `defer`, and a model change reaches them through their own surface's queue.

use std::{
    cell::{Cell, OnceCell, Ref, RefCell},
    collections::HashMap,
    future::Future,
    marker::PhantomData,
    rc::{Rc, Weak},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use glib::thread_guard::ThreadGuard;
use rune::{
    App, AppHandle, AppSpec, Availability, Cx, Drag, El, FieldMenuRequest, HelpLook, KeyEvent,
    OverlayHandle, OverlaySpec, TextEdit, Tx, WindowSpec,
};

use super::{Shell, ShellState, kit::Colors, layers, styles};

static APP: OnceLock<AppHandle<Shell>> = OnceLock::new();
static REDUCE_MOTION: AtomicBool = AtomicBool::new(false);
/// `Ok` once a surface was shown, or why the first one could not be.
static STARTED: OnceLock<Result<(), String>> = OnceLock::new();

thread_local! {
    static MODEL: RefCell<Option<Model>> = const { RefCell::new(None) };
    static SURFACES: RefCell<Vec<Weak<dyn Fn()>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn install(app: AppHandle<Shell>) {
    let _ = APP.set(app);
}

/// Run on the shell after the current event. Callable from any thread.
pub(super) fn post(f: impl FnOnce(&mut Shell, &mut Tx) + Send + 'static) {
    if let Some(app) = APP.get() {
        app.update(f);
    }
}

/// `post` for work that stays on the UI thread, such as a view's handler.
pub(super) fn defer(f: impl FnOnce(&mut Shell, &mut Tx) + 'static) {
    let f = ThreadGuard::new(f);
    post(move |shell, tx| (f.into_inner())(shell, tx));
}

/// Run on the shell and wait for its answer. `None` once the shell is gone.
pub(super) async fn ask<R: Send + 'static>(
    f: impl FnOnce(&mut Shell, &mut Tx) -> R + Send + 'static,
) -> Option<R> {
    let (reply, answer) = async_channel::bounded(1);
    post(move |shell, tx| {
        let _ = reply.try_send(f(shell, tx));
    });
    answer.recv().await.ok()
}

pub(super) fn app() -> &'static AppHandle<Shell> {
    APP.get().expect("the shell is running")
}

/// Why the compositor can't show the shell at all.
pub(super) fn failure() -> anyhow::Result<()> {
    match STARTED.get() {
        Some(Err(error)) => anyhow::bail!("cannot open a layer surface: {error}"),
        _ => Ok(()),
    }
}

// Background work ----------------------------------------------------------------------------

static TASKS: LazyLock<tokio::runtime::Handle> = LazyLock::new(|| {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("task runtime");
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("mithshell-tasks".into())
        .spawn(move || runtime.block_on(std::future::pending::<()>()))
        .expect("task thread");
    handle
});

/// Dropping a task cancels it. A result queued for the UI thread is dropped too when it comes from
/// `after` or `Me::task`; work that `spawn`'s future posted itself still runs.
#[must_use = "dropping a task cancels it"]
pub(super) struct Task {
    abort: tokio::task::AbortHandle,
    live: Arc<AtomicBool>,
    timer: Option<u64>,
    /// `timer` names an entry of this thread.
    _thread: PhantomData<Rc<()>>,
}

impl Task {
    fn new(abort: tokio::task::AbortHandle, live: Arc<AtomicBool>) -> Self {
        Self {
            abort,
            live,
            timer: None,
            _thread: PhantomData,
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Relaxed);
        self.abort.abort();
        if let Some(id) = self.timer {
            let work = TIMERS.with(|timers| timers.borrow_mut().remove(&id));
            drop(work);
        }
    }
}

/// Run a future on the shared task thread. It must not block: use `background` for that.
pub(super) fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Task {
    Task::new(
        TASKS.spawn(future).abort_handle(),
        Arc::new(AtomicBool::new(true)),
    )
}

pub(super) fn detach(future: impl Future<Output = ()> + Send + 'static) {
    TASKS.spawn(future);
}

/// Blocking work off the UI thread; await its result from a task.
pub(super) async fn background<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    let (reply, answer) = async_channel::bounded(1);
    if let Err(error) = rune::task::spawn("mithshell-work", move || {
        let _ = reply.try_send(work());
    }) {
        log::error!("cannot start background work: {error}");
    }
    answer.recv().await.ok()
}

/// Blocking work off the UI thread without a result.
pub(super) fn work(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = rune::task::spawn("mithshell-work", work) {
        log::error!("cannot start background work: {error}");
    }
}

fn timer(delay: Duration, fire: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> Task {
    let live = Arc::new(AtomicBool::new(true));
    let alive = live.clone();
    let sleep = TASKS.spawn(async move {
        tokio::time::sleep(delay).await;
        fire(alive);
    });
    Task::new(sleep.abort_handle(), live)
}

pub(super) fn after(delay: Duration, f: impl FnOnce(&mut Shell, &mut Tx) + Send + 'static) -> Task {
    timer(delay, move |live| {
        post(move |shell, tx| {
            if live.load(Ordering::Relaxed) {
                f(shell, tx);
            }
        });
    })
}

// Model --------------------------------------------------------------------------------------

/// Service state shared by every surface.
#[derive(Clone)]
pub(super) struct Model(Rc<ModelInner>);

struct ModelInner {
    state: RefCell<ShellState>,
    observers: RefCell<Vec<Weak<dyn Fn()>>>,
}

/// Keeps an observer registered.
pub(super) type Subscription = Rc<dyn Fn()>;

impl Model {
    pub(super) fn install(state: ShellState) -> Self {
        let model = Self(Rc::new(ModelInner {
            state: RefCell::new(state),
            observers: RefCell::default(),
        }));
        MODEL.with(|slot| *slot.borrow_mut() = Some(model.clone()));
        model
    }

    pub(super) fn read(&self) -> Ref<'_, ShellState> {
        self.0.state.borrow()
    }

    /// Change the state and tell every observer.
    pub(super) fn update<R>(&self, f: impl FnOnce(&mut ShellState) -> R) -> R {
        let result = self.update_quietly(f);
        self.notify();
        result
    }

    pub(super) fn update_quietly<R>(&self, f: impl FnOnce(&mut ShellState) -> R) -> R {
        f(&mut self.0.state.borrow_mut())
    }

    pub(super) fn notify(&self) {
        let observers: Vec<_> = {
            let mut observers = self.0.observers.borrow_mut();
            observers.retain(|observer| observer.strong_count() != 0);
            observers.iter().filter_map(Weak::upgrade).collect()
        };
        for observer in observers {
            observer();
        }
    }

    /// `f` runs inside the change: it may read the model and queue work, not borrow a view.
    pub(super) fn observe(&self, f: impl Fn() + 'static) -> Subscription {
        let observer: Subscription = Rc::new(f);
        self.0.observers.borrow_mut().push(Rc::downgrade(&observer));
        observer
    }
}

pub(super) fn model() -> Model {
    MODEL.with(|model| model.borrow().clone().expect("the model is installed"))
}

// Surfaces -----------------------------------------------------------------------------------

/// The state Rune holds for each surface. Handlers of any view, embedded or not, take this type;
/// `Me` adapts the view's own methods to it.
pub(super) struct State {
    view: Rc<dyn Root>,
    /// The surface's text field, if it has one. Rune edits it in place, so it can't live in a view.
    pub(super) edit: TextEdit,
    moving: bool,
}

pub(super) type Handle = OverlayHandle<State>;

/// What shows a view.
#[derive(Clone)]
enum Target {
    Layer(Handle),
    /// Only a detached launcher has a regular window.
    Window(AppHandle<State>),
}

impl Target {
    fn update(&self, f: impl FnOnce(&mut State, &mut Tx) + Send + 'static) {
        match self {
            Self::Layer(layer) => layer.update(f),
            Self::Window(window) => window.update(f),
        }
    }

    fn update_if(&self, f: impl FnOnce(&mut State, &mut Tx) -> bool + Send + 'static) {
        match self {
            Self::Layer(layer) => layer.update_if(f),
            Self::Window(window) => window.update_if(f),
        }
    }

    fn close(&self) {
        match self {
            Self::Layer(layer) => layer.close(),
            Self::Window(window) => window.close(),
        }
    }
}

impl State {
    /// Where the surface is on its output. Its handlers get coordinates relative to that.
    pub(super) fn origin(&self) -> (f32, f32) {
        self.view.origin()
    }
}

/// Whether two handles are of one surface.
pub(super) fn same_surface(a: &Handle, b: &Handle) -> bool {
    Arc::ptr_eq(&a.shared, &b.shared)
}

/// What the view needs after its state was polled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Frame {
    #[default]
    Idle,
    /// Rebuild once.
    Changed,
    /// Rebuild now and poll again on the next frame.
    Moving,
}

pub(super) trait View: Sized + 'static {
    /// Rebuild through `model_changed` whenever the model changes.
    const OBSERVES_MODEL: bool = false;

    fn view(&self, me: &Me<Self>, edit: &TextEdit, cx: &mut Cx<State>) -> El;

    /// Runs once, before the first frame.
    fn attached(&mut self, _: &Me<Self>) {}

    /// Advance clocks and animations. Runs at the start of each frame and after each event.
    fn poll(&mut self, _: &mut Tx) -> Frame {
        Frame::Idle
    }

    /// Return whether the key was used. Escape otherwise dismisses the innermost surface.
    fn key(&mut self, _: &KeyEvent, _: &mut Tx) -> bool {
        false
    }

    /// `key` for a view with a text field.
    fn key_edit(&mut self, event: &KeyEvent, _: &mut TextEdit, tx: &mut Tx) -> bool {
        self.key(event, tx)
    }

    /// The text field asks for its context menu: answer with `Tx::resolve_field_menu`.
    fn field_menu(&mut self, _: FieldMenuRequest, tx: &mut Tx) {
        tx.resolve_field_menu(None);
    }

    /// The compositor or the user closed the view's regular window.
    fn closed(&mut self) {}

    /// The compositor refused or closed the surface. Return whether the view deals with it; the
    /// shell otherwise ends when this was its first surface.
    fn refused(&mut self, _: &str) -> bool {
        false
    }

    /// The surface's top left on its output, if it opens menus. Wayland doesn't tell.
    fn origin(&self) -> (f32, f32) {
        (0., 0.)
    }

    /// Return whether the view reads something that changed.
    fn model_changed(&mut self, _: &mut Tx) -> bool {
        true
    }
}

/// A view on its surface: what handlers, timers and tasks hold. It doesn't keep the view alive.
pub(super) struct Me<V> {
    view: Weak<RefCell<V>>,
    target: Target,
}

impl<V> Clone for Me<V> {
    fn clone(&self) -> Self {
        Self {
            view: self.view.clone(),
            target: self.target.clone(),
        }
    }
}

impl<V: 'static> Me<V> {
    /// `view`, embedded in `surface`.
    pub(super) fn new(view: &Rc<RefCell<V>>, surface: &Handle) -> Self {
        Self::embedded(Rc::downgrade(view), surface)
    }

    /// `new` for a view that is still being made.
    pub(super) fn embedded(view: Weak<RefCell<V>>, surface: &Handle) -> Self {
        Self {
            view,
            target: Target::Layer(surface.clone()),
        }
    }

    /// The layer surface. A view in a regular window has none.
    pub(super) fn surface(&self) -> &Handle {
        match &self.target {
            Target::Layer(layer) => layer,
            Target::Window(_) => unreachable!("a regular window is not a layer surface"),
        }
    }

    /// Change the view at once and rebuild it. Its own handlers can't call this: they borrow it.
    pub(super) fn update<R>(&self, f: impl FnOnce(&mut V) -> R) -> Option<R> {
        let result = f(&mut self.view.upgrade()?.borrow_mut());
        self.redraw();
        Some(result)
    }

    /// A press handler. The surface rebuilds after it.
    pub(super) fn on(
        &self,
        f: impl Fn(&mut V, &mut Tx) + 'static,
    ) -> impl Fn(&mut State, &mut Tx) + 'static {
        let view = self.view.clone();
        move |_, tx| {
            if let Some(view) = view.upgrade() {
                f(&mut view.borrow_mut(), tx);
            }
        }
    }

    /// `on` for handlers with an argument: hover, wheel, drag, layout.
    pub(super) fn on_with<A: 'static, R: Default>(
        &self,
        f: impl Fn(&mut V, A, &mut Tx) -> R + 'static,
    ) -> impl Fn(&mut State, A, &mut Tx) -> R + 'static {
        let view = self.view.clone();
        move |_, argument, tx| {
            view.upgrade()
                .map(|view| f(&mut view.borrow_mut(), argument, tx))
                .unwrap_or_default()
        }
    }

    /// `on` for a key handler.
    pub(super) fn on_key(
        &self,
        f: impl Fn(&mut V, &KeyEvent, &mut Tx) -> bool + 'static,
    ) -> impl Fn(&mut State, &KeyEvent, &mut Tx) -> bool + 'static {
        let view = self.view.clone();
        move |_, event, tx| {
            view.upgrade()
                .is_some_and(|view| f(&mut view.borrow_mut(), event, tx))
        }
    }

    /// `on` for a drag.
    pub(super) fn on_drag(
        &self,
        f: impl Fn(&mut V, &mut Drag, &mut Tx) + 'static,
    ) -> impl Fn(&mut State, &mut Drag, &mut Tx) + 'static {
        let view = self.view.clone();
        move |_, drag, tx| {
            if let Some(view) = view.upgrade() {
                f(&mut view.borrow_mut(), drag, tx);
            }
        }
    }

    /// `on` for a handler that reads or changes the surface's text field.
    pub(super) fn on_edit(
        &self,
        f: impl Fn(&mut V, &mut TextEdit, &mut Tx) + 'static,
    ) -> impl Fn(&mut State, &mut Tx) + 'static {
        let view = self.view.clone();
        move |state, tx| {
            if let Some(view) = view.upgrade() {
                f(&mut view.borrow_mut(), &mut state.edit, tx);
            }
        }
    }

    /// `on_edit` for a key handler.
    pub(super) fn on_key_edit(
        &self,
        f: impl Fn(&mut V, &KeyEvent, &mut TextEdit, &mut Tx) -> bool + 'static,
    ) -> impl Fn(&mut State, &KeyEvent, &mut Tx) -> bool + 'static {
        let view = self.view.clone();
        move |state, event, tx| {
            view.upgrade()
                .is_some_and(|view| f(&mut view.borrow_mut(), event, &mut state.edit, tx))
        }
    }

    /// Change the view in the surface's next turn, then rebuild it.
    pub(super) fn send(&self, f: impl FnOnce(&mut V, &mut Tx) + 'static) {
        self.send_edit(move |view, _, tx| f(view, tx));
    }

    /// `send` for work that reads or changes the surface's text field.
    pub(super) fn send_edit(&self, f: impl FnOnce(&mut V, &mut TextEdit, &mut Tx) + 'static) {
        let work = ThreadGuard::new((self.view.clone(), f));
        self.target.update(move |state, tx| {
            let (view, f) = work.into_inner();
            if let Some(view) = view.upgrade() {
                f(&mut view.borrow_mut(), &mut state.edit, tx);
            }
        });
    }

    pub(super) fn redraw(&self) {
        self.target.update(|_, _| {});
    }

    /// `send` after a delay.
    pub(super) fn after(&self, delay: Duration, f: impl FnOnce(&mut V, &mut Tx) + 'static) -> Task {
        // `sleep` needs the runtime, so it can't be called before the task runs.
        let sleep = async move { tokio::time::sleep(delay).await };
        self.task(sleep, |view, (), tx| f(view, tx))
    }

    /// `send` with the answer of a future that runs on the shared task thread, as in `spawn`.
    pub(super) fn task<R: Send + 'static>(
        &self,
        future: impl Future<Output = R> + Send + 'static,
        f: impl FnOnce(&mut V, R, &mut Tx) + 'static,
    ) -> Task {
        let view = self.view.clone();
        let (reply, answer) = async_channel::bounded(1);
        let id = NEXT_TIMER.with(|next| next.replace(next.get() + 1));
        TIMERS.with(|timers| {
            timers.borrow_mut().insert(
                id,
                Box::new(move |tx| {
                    if let (Some(view), Ok(answer)) = (view.upgrade(), answer.try_recv()) {
                        f(&mut view.borrow_mut(), answer, tx);
                    }
                }),
            )
        });
        let target = self.target.clone();
        let mut task = spawn(async move {
            let _ = reply.try_send(future.await);
            target.update_if(move |_, tx| {
                let work = TIMERS.with(|timers| timers.borrow_mut().remove(&id));
                work.map(|work| work(tx)).is_some()
            });
        });
        task.timer = Some(id);
        task
    }
}

type Timer = Box<dyn FnOnce(&mut Tx)>;

thread_local! {
    static NEXT_TIMER: Cell<u64> = const { Cell::new(0) };
    static NEXT_WINDOW: Cell<u64> = const { Cell::new(0) };
    static TIMERS: RefCell<HashMap<u64, Timer>> = RefCell::default();
}

/// A surface's root view with its type erased.
trait Root {
    fn view(&self, edit: &TextEdit, cx: &mut Cx<State>) -> El;
    fn poll(&self, tx: &mut Tx) -> Frame;
    fn key(&self, event: &KeyEvent, edit: &mut TextEdit, tx: &mut Tx) -> bool;
    fn field_menu(&self, request: FieldMenuRequest, tx: &mut Tx);
    fn closed(&self);
    fn origin(&self) -> (f32, f32);
    fn failure(&self) -> Option<String>;
    fn refused(&self, error: &str) -> bool;
}

struct Rooted<V> {
    view: Rc<RefCell<V>>,
    me: OnceCell<Me<V>>,
}

impl<V: View> Root for Rooted<V> {
    fn view(&self, edit: &TextEdit, cx: &mut Cx<State>) -> El {
        let me = self.me.get().expect("the surface is attached");
        self.view.borrow().view(me, edit, cx)
    }

    fn poll(&self, tx: &mut Tx) -> Frame {
        self.view.borrow_mut().poll(tx)
    }

    fn key(&self, event: &KeyEvent, edit: &mut TextEdit, tx: &mut Tx) -> bool {
        self.view.borrow_mut().key_edit(event, edit, tx)
    }

    fn field_menu(&self, request: FieldMenuRequest, tx: &mut Tx) {
        self.view.borrow_mut().field_menu(request, tx);
    }

    fn closed(&self) {
        self.view.borrow_mut().closed();
    }

    fn origin(&self) -> (f32, f32) {
        self.view.borrow().origin()
    }

    fn failure(&self) -> Option<String> {
        match &self.me.get()?.target {
            Target::Layer(layer) => layer.failure(),
            Target::Window(window) => window.window_error(),
        }
    }

    fn refused(&self, error: &str) -> bool {
        self.view.borrow_mut().refused(error)
    }
}

fn root_view(state: &State, cx: &mut Cx<State>) -> El {
    cx.reduced_motion(reduce_motion());
    // Every button is a tab stop, takes focus from a click, and answers Return.
    cx.web_focus();
    let colors = Colors::from(&*styles::palette());
    cx.help_look(
        HelpLook::system(true)
            .fill(colors.raised.into())
            .ink(colors.text.into()),
    );
    // A focused control's keys bubble to the root; without focus they arrive at `on_key`.
    state
        .view
        .view(&state.edit, cx)
        .instant_changes()
        .chain_on_key(root_key)
}

fn root_poll(state: &mut State, _: f64, tx: &mut Tx) -> bool {
    let frame = state.view.poll(tx);
    if frame == Frame::Moving {
        // Rune paces wakes with a timer that runs late. With a frame to wait for, it draws the
        // next one when the compositor asks. The wake is for when no frame is shown.
        tx.after_presented(|_: &mut State, _, tx| tx.live_only());
        tx.wake_after(Duration::ZERO);
    }
    // The last moving frame drew just short of the end.
    let landed = std::mem::replace(&mut state.moving, frame == Frame::Moving);
    frame != Frame::Idle || landed
}

fn root_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    state.view.key(event, &mut state.edit, tx) || layers::is_escape(event) && layers::dismiss(true)
}

fn root_field_menu(state: &mut State, request: FieldMenuRequest, tx: &mut Tx) {
    state.view.field_menu(request, tx);
}

/// An overlay spec for any view. Changes snap by default, as the shell's own clocks drive its
/// motion: use `El::animated_changes` where Rune's springs and curves should.
pub(super) fn spec(namespace: &'static str, size: (f32, f32)) -> OverlaySpec<State> {
    fn availability(state: &mut State, availability: Availability, _: &mut Tx) {
        match availability {
            Availability::Unknown => {}
            Availability::Available => drop(STARTED.set(Ok(()))),
            Availability::Unavailable => {
                let error = state
                    .view
                    .failure()
                    .unwrap_or_else(|| "it was refused".into());
                log::warn!("a surface closed: {error}");
                if !state.view.refused(&error) && STARTED.set(Err(error)).is_ok() {
                    app().quit();
                }
            }
        }
    }
    OverlaySpec::new(namespace, size, root_view)
        .poll(root_poll)
        .on_key(root_key)
        .on_field_menu(root_field_menu)
        .on_availability(availability)
}

/// Owns a mapped surface: dropping it closes the surface.
pub(super) struct Surface<V: 'static> {
    view: Rc<RefCell<V>>,
    me: Me<V>,
    _redraw: Rc<dyn Fn()>,
    _model: Option<Subscription>,
}

impl<V> Drop for Surface<V> {
    fn drop(&mut self) {
        self.me.target.close();
    }
}

impl<V: View> Surface<V> {
    /// Create the surface on the next turn of the event loop. It stays hidden until `show`.
    pub(super) fn create(spec: OverlaySpec<State>, view: V) -> Self {
        let view = Rc::new(RefCell::new(view));
        Self::mount(view, TextEdit::default(), |state| {
            let parts = ThreadGuard::new((spec, state));
            Target::Layer(app().overlay(move || parts.into_inner()))
        })
    }

    /// Show `view` and its text field in a regular window instead of the surface it was on.
    pub(super) fn window(
        view: Rc<RefCell<V>>,
        edit: TextEdit,
        app_id: &'static str,
        title: &'static str,
        size: (f32, f32),
    ) -> Self {
        Self::mount(view, edit, |state| {
            let mut spec = AppSpec::without_init(title, size, root_view);
            spec.min_size = Some((size.0 / 2., size.1 / 2.));
            spec.poll = Some(root_poll);
            spec.on_key = Some(root_key);
            let window = App::new_with(spec, move || state)
                .app_id(app_id)
                .on_field_menu(root_field_menu)
                .on_close(|state, _| state.view.closed());
            let handle = window.handle();
            // Open windows need distinct keys.
            let key = NEXT_WINDOW.with(|next| next.replace(next.get() + 1));
            rune::open_window(WindowSpec::from_app(format!("{app_id}-{key}"), window));
            Target::Window(handle)
        })
    }

    fn mount(view: Rc<RefCell<V>>, edit: TextEdit, open: impl FnOnce(State) -> Target) -> Self {
        let root = Rc::new(Rooted {
            view: view.clone(),
            me: OnceCell::new(),
        });
        let target = open(State {
            view: root.clone(),
            edit,
            moving: false,
        });
        let me = Me {
            view: Rc::downgrade(&view),
            target: target.clone(),
        };
        let _ = root.me.set(me.clone());
        view.borrow_mut().attached(&me);
        let redraw: Rc<dyn Fn()> = Rc::new({
            let target = target.clone();
            move || target.update(|_, _| {})
        });
        SURFACES.with(|surfaces| {
            let mut surfaces = surfaces.borrow_mut();
            surfaces.retain(|surface| surface.strong_count() != 0);
            surfaces.push(Rc::downgrade(&redraw));
        });
        let observed = V::OBSERVES_MODEL.then(|| {
            let view = Rc::downgrade(&view);
            model().observe(move || {
                let view = ThreadGuard::new(view.clone());
                target.update_if(move |_, tx| {
                    let view = view.into_inner().upgrade();
                    view.is_some_and(|view| view.borrow_mut().model_changed(tx))
                });
            })
        });
        Self {
            _model: observed,
            _redraw: redraw,
            me,
            view,
        }
    }

    pub(super) fn open(spec: OverlaySpec<State>, view: V) -> Self {
        let surface = Self::create(spec, view);
        surface.handle().show();
        surface
    }

    pub(super) fn handle(&self) -> &Handle {
        self.me.surface()
    }

    pub(super) fn view(&self) -> &Rc<RefCell<V>> {
        &self.view
    }

    /// Bring a regular window to the front. A layer surface always is.
    pub(super) fn activate(&self) {
        if let Target::Window(window) = &self.me.target {
            window.focus();
        }
    }

    pub(super) fn me(&self) -> &Me<V> {
        &self.me
    }

    pub(super) fn read(&self) -> Ref<'_, V> {
        self.view.borrow()
    }

    /// Change the view at once and rebuild it on the next frame.
    pub(super) fn update<R>(&self, f: impl FnOnce(&mut V) -> R) -> R {
        let result = f(&mut self.view.borrow_mut());
        self.me.redraw();
        result
    }

    /// `update` that rebuilds the view only if `f` returns that it looks different.
    pub(super) fn update_if(&self, f: impl FnOnce(&mut V) -> bool) {
        if f(&mut self.view.borrow_mut()) {
            self.me.redraw();
        }
    }
}

/// Rebuild every surface after a style, palette or motion preference change.
pub(super) fn refresh() {
    let surfaces: Vec<_> =
        SURFACES.with(|surfaces| surfaces.borrow().iter().filter_map(Weak::upgrade).collect());
    for redraw in surfaces {
        redraw();
    }
}

pub(super) fn reduce_motion() -> bool {
    REDUCE_MOTION.load(Ordering::Relaxed)
}

pub(super) fn set_reduce_motion(on: bool) {
    if REDUCE_MOTION.swap(on, Ordering::Relaxed) != on {
        refresh();
    }
}
