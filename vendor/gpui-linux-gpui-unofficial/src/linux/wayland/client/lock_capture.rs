use std::{
    cell::Cell,
    collections::HashSet,
    fs::File,
    net::Shutdown,
    os::fd::AsFd as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::session_lock::{CaptureFrame, CaptureNotify, CaptureRequest};
use wayland_protocols::ext::{
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy,
        ext_image_copy_capture_session_v1 as capture,
    },
    workspace::v1::client::{
        ext_workspace_group_handle_v1 as group, ext_workspace_handle_v1 as workspace,
        ext_workspace_manager_v1 as workspaces,
    },
};

use super::*;

mod lock_notify {
    use wayland_client;

    mod __interfaces {
        wayland_scanner::generate_interfaces!(
            "src/linux/wayland/client/hyprland-lock-notify-v1.xml"
        );
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("src/linux/wayland/client/hyprland-lock-notify-v1.xml");
}

mod workspace_source {
    use wayland_client;
    use wayland_protocols::ext::{image_capture_source::v1::client::*, workspace::v1::client::*};

    mod __interfaces {
        use wayland_protocols::ext::{
            image_capture_source::v1::client::__interfaces::*,
            workspace::v1::client::__interfaces::*,
        };
        wayland_scanner::generate_interfaces!(
            "src/linux/wayland/client/hyprland-workspace-image-capture-source-v1.xml"
        );
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "src/linux/wayland/client/hyprland-workspace-image-capture-source-v1.xml"
    );
}

use lock_notify::{
    hyprland_lock_notification_v1 as notification,
    hyprland_lock_notifier_v1::HyprlandLockNotifierV1,
};
use workspace_source::hyprland_workspace_image_capture_source_manager_v1 as source;

const QUIET: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Locked,
    QuietSince(Instant),
}

impl Gate {
    fn allows(self, now: Instant) -> bool {
        matches!(self, Self::QuietSince(since) if now.saturating_duration_since(since) >= QUIET)
    }
}

#[derive(Clone)]
pub(super) struct LockWatch {
    _notification: notification::HyprlandLockNotificationV1,
    gate: Rc<Cell<Gate>>,
}

impl LockWatch {
    pub(super) fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<WaylandClientStatePtr>,
    ) -> Option<Self> {
        // No ordinary output screenshot: it can include a foreign lock surface before Locked.
        if !globals.contents().with_list(|list| {
            [
                source::HyprlandWorkspaceImageCaptureSourceManagerV1::interface(),
                workspaces::ExtWorkspaceManagerV1::interface(),
                copy::ExtImageCopyCaptureManagerV1::interface(),
            ]
            .iter()
            .all(|required| list.iter().any(|global| global.interface == required.name))
        }) {
            return None;
        }
        let manager: HyprlandLockNotifierV1 = globals.bind(qh, 1..=1, ()).ok()?;
        // The primary startup roundtrip delivers an initial Locked event if required.
        let notification = manager.get_lock_notification(qh, ());
        manager.destroy();
        Some(Self {
            _notification: notification,
            gate: Rc::new(Cell::new(Gate::QuietSince(Instant::now()))),
        })
    }

    pub(super) fn released(&self) {
        self.gate.set(Gate::QuietSince(Instant::now()));
    }
}

delegate_noop!(WaylandClientStatePtr: ignore HyprlandLockNotifierV1);

impl Dispatch<notification::HyprlandLockNotificationV1, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &notification::HyprlandLockNotificationV1,
        event: notification::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(watch) = &this.get_client().borrow().globals.lock_watch {
            match event {
                notification::Event::Locked => watch.gate.set(Gate::Locked),
                notification::Event::Unlocked => watch.released(),
            }
        }
    }
}

#[derive(Default)]
struct WorkerSocket {
    cancelled: AtomicBool,
    socket: Mutex<Option<UnixStream>>,
}

impl WorkerSocket {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        // The lock thread must not wait for a worker descheduled during setup.
        if let Ok(mut slot) = self.socket.try_lock()
            && let Some(socket) = slot.take()
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn register(&self, socket: &UnixStream) -> Option<()> {
        let clone = socket.try_clone().ok()?;
        *self.socket.lock().ok()? = Some(clone);
        (!self.cancelled.load(Ordering::SeqCst)).then_some(())
    }
}

impl WaylandConnection {
    pub(crate) fn capture_lock_outputs(
        &self,
        deadline: Instant,
        notify: CaptureNotify,
    ) -> Option<CaptureRequest> {
        let (gate, outputs) = {
            let state = self.0.borrow();
            let gate = state.globals.lock_watch.as_ref()?.gate.clone();
            if !gate.get().allows(Instant::now()) || state.globals.session_lock.borrow().is_some() {
                return None;
            }
            let outputs = state
                .output_globals
                .iter()
                .filter_map(|(&name, (object, generation))| {
                    state
                        .outputs
                        .contains_key(object)
                        .then_some((name, *generation))
                })
                .collect::<HashMap<_, _>>();
            if outputs.is_empty() || outputs.len() > 8 {
                return None;
            }
            (gate, outputs)
        };
        let primary = UnixStream::from(self.session_lock_socket().ok()?);
        let worker = Arc::new(WorkerSocket::default());
        let control = worker.clone();
        std::thread::Builder::new()
            .name("lock-capture".into())
            .spawn(move || {
                let images = Capture::run(primary, outputs, deadline, &worker).unwrap_or_default();
                notify(images);
            })
            .ok()?;
        let started = gate.get();
        Some(CaptureRequest::new(
            move || control.cancel(),
            move || gate.get() == started,
        ))
    }
}

#[cfg(target_os = "linux")]
fn peer(socket: &UnixStream) -> Option<(i32, u32, u32)> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of_val(&credentials) as libc::socklen_t;
    // SAFETY: getsockopt receives a live socket and a correctly sized buffer.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut len,
        )
    };
    (result == 0 && len as usize == size_of_val(&credentials) && credentials.pid > 0).then_some((
        credentials.pid,
        credentials.uid,
        credentials.gid,
    ))
}

#[cfg(not(target_os = "linux"))]
fn peer(_: &UnixStream) -> Option<(i32, u32, u32)> {
    None
}

#[derive(Default)]
struct Capture {
    wanted: HashMap<u32, u64>,
    outputs: HashMap<u32, wl_output::WlOutput>,
    groups: HashMap<group::ExtWorkspaceGroupHandleV1, Group>,
    active: HashSet<workspace::ExtWorkspaceHandleV1>,
    source: Option<source::HyprlandWorkspaceImageCaptureSourceManagerV1>,
    copier: Option<copy::ExtImageCopyCaptureManagerV1>,
    shm: Option<wl_shm::WlShm>,
    workspace_global: Option<u32>,
    registry_done: bool,
    workspace_done: bool,
    selected: HashMap<u32, workspace::ExtWorkspaceHandleV1>,
    pending: HashMap<u32, Pending>,
    images: Vec<CaptureFrame>,
}

#[derive(Default)]
struct Group {
    outputs: HashSet<wl_output::WlOutput>,
    workspaces: HashSet<workspace::ExtWorkspaceHandleV1>,
}

struct Pending {
    size: (u32, u32),
    argb: bool,
    buffer: Option<(CaptureFrame, wl_buffer::WlBuffer)>,
    normal_transform: bool,
}

impl Capture {
    fn run(
        primary: UnixStream,
        wanted: HashMap<u32, u64>,
        deadline: Instant,
        control: &WorkerSocket,
    ) -> Option<Vec<CaptureFrame>> {
        let credentials = peer(&primary)?;
        let address = primary.peer_addr().ok()?;
        let path = address.as_pathname()?;
        let socket = smol::block_on(smol::future::race(
            async { smol::Async::<UnixStream>::connect(path).await.ok() },
            async {
                smol::Timer::at(deadline).await;
                None
            },
        ))?
        .into_inner()
        .ok()?;
        if peer(&socket) != Some(credentials) || Instant::now() >= deadline {
            return None;
        }
        control.register(&socket)?;
        let conn = Connection::from_socket(socket).ok()?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        conn.display().sync(&qh, ());
        let mut state = Self {
            wanted,
            ..Self::default()
        };
        let mut started = false;
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            queue.dispatch_pending(&mut state).ok()?;
            if conn.backend().last_error().is_some() {
                return None;
            }
            if std::mem::take(&mut state.registry_done) {
                let name = state.workspace_global?;
                registry.bind::<workspaces::ExtWorkspaceManagerV1, _, _>(name, 1, &qh, ());
            }
            if !started && state.workspace_done {
                state.start(&qh)?;
                started = true;
            }
            if started && state.pending.is_empty() {
                return Some(state.images);
            }
            queue.flush().ok()?;
            let Some(read) = queue.prepare_read() else {
                continue;
            };
            let mut poll = libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as i32;
            // SAFETY: poll gets one initialized descriptor while its read guard owns the fd.
            if wait == 0 || unsafe { libc::poll(&raw mut poll, 1, wait) } <= 0 {
                return None;
            }
            read.read().ok()?;
        }
    }

    fn start(&mut self, qh: &QueueHandle<Self>) -> Option<()> {
        let source = self.source.as_ref()?;
        let copier = self.copier.as_ref()?;
        self.shm.as_ref()?;
        for (&id, output) in &self.outputs {
            let Some(workspace) = active_workspace(self.groups.values(), &self.active, output)
            else {
                continue;
            };
            let image = source.create_source(workspace, source::CaptureMode::Everything, qh, ());
            copier.create_session(&image, copy::Options::empty(), qh, id);
            image.destroy();
            self.selected.insert(id, workspace.clone());
            self.pending.insert(
                id,
                Pending {
                    size: (0, 0),
                    argb: false,
                    buffer: None,
                    normal_transform: false,
                },
            );
        }
        Some(())
    }

    fn invalidate_moved_workspaces(&mut self) {
        // A source follows its workspace, even if it moves away and back before Ready.
        self.selected.retain(|id, workspace| {
            self.outputs
                .get(id)
                .and_then(|output| active_workspace(self.groups.values(), &self.active, output))
                == Some(workspace)
        });
        self.images.retain(|image| {
            self.selected
                .keys()
                .any(|id| self.wanted.get(id) == Some(&image.output))
        });
    }
}

fn active_workspace<'a>(
    groups: impl Iterator<Item = &'a Group>,
    active: &'a HashSet<workspace::ExtWorkspaceHandleV1>,
    output: &wl_output::WlOutput,
) -> Option<&'a workspace::ExtWorkspaceHandleV1> {
    let mut visible = groups
        .filter(|group| group.outputs.contains(output))
        .flat_map(|group| group.workspaces.intersection(active));
    let workspace = visible.next()?;
    visible.next().is_none().then_some(workspace)
}

impl Dispatch<wl_registry::WlRegistry, ()> for Capture {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } => match interface.as_str() {
                "wl_output" if state.wanted.contains_key(&name) => {
                    state.outputs.insert(name, registry.bind(name, 1, qh, ()));
                }
                "ext_workspace_manager_v1" => state.workspace_global = Some(name),
                "hyprland_workspace_image_capture_source_manager_v1" => {
                    state.source = Some(registry.bind(name, 1, qh, ()))
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.copier = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.remove(&name);
                state.selected.remove(&name);
                state.pending.remove(&name);
                if let Some(generation) = state.wanted.remove(&name) {
                    state.images.retain(|image| image.output != generation);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for Capture {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.registry_done = true;
    }
}

impl Dispatch<workspaces::ExtWorkspaceManagerV1, ()> for Capture {
    wayland_client::event_created_child!(Capture, workspaces::ExtWorkspaceManagerV1, [
        workspaces::EVT_WORKSPACE_GROUP_OPCODE => (group::ExtWorkspaceGroupHandleV1, ()),
        workspaces::EVT_WORKSPACE_OPCODE => (workspace::ExtWorkspaceHandleV1, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &workspaces::ExtWorkspaceManagerV1,
        event: workspaces::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let workspaces::Event::Done = event {
            state.workspace_done = true;
        }
    }
}

impl Dispatch<group::ExtWorkspaceGroupHandleV1, ()> for Capture {
    fn event(
        state: &mut Self,
        proxy: &group::ExtWorkspaceGroupHandleV1,
        event: group::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let group = state.groups.entry(proxy.clone()).or_default();
        match event {
            group::Event::OutputEnter { output } => {
                group.outputs.insert(output);
            }
            group::Event::OutputLeave { output } => {
                group.outputs.remove(&output);
            }
            group::Event::WorkspaceEnter { workspace } => {
                group.workspaces.insert(workspace);
            }
            group::Event::WorkspaceLeave { workspace } => {
                group.workspaces.remove(&workspace);
            }
            group::Event::Removed => {
                state.groups.remove(proxy);
            }
            _ => return,
        }
        state.invalidate_moved_workspaces();
    }
}

impl Dispatch<workspace::ExtWorkspaceHandleV1, ()> for Capture {
    fn event(
        state: &mut Self,
        proxy: &workspace::ExtWorkspaceHandleV1,
        event: workspace::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            workspace::Event::State {
                state: WEnum::Value(flags),
            } if flags.contains(workspace::State::Active) => {
                state.active.insert(proxy.clone());
            }
            workspace::Event::State { .. } | workspace::Event::Removed => {
                state.active.remove(proxy);
            }
            _ => return,
        }
        state.invalidate_moved_workspaces();
    }
}

impl Dispatch<capture::ExtImageCopyCaptureSessionV1, u32> for Capture {
    fn event(
        state: &mut Self,
        session: &capture::ExtImageCopyCaptureSessionV1,
        event: capture::Event,
        id: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(pending) = state.pending.get_mut(id) else {
            return;
        };
        match event {
            capture::Event::BufferSize { width, height } => pending.size = (width, height),
            capture::Event::ShmFormat { format } => {
                pending.argb |= format == WEnum::Value(wl_shm::Format::Argb8888)
            }
            capture::Event::Done if pending.buffer.is_none() => {
                let buffers = state
                    .wanted
                    .get(id)
                    .zip(state.shm.as_ref())
                    .and_then(|(&generation, shm)| pending.allocate(generation, shm, qh));
                if let Some((image, buffer)) = buffers {
                    let frame = session.create_frame(qh, *id);
                    frame.attach_buffer(&buffer);
                    frame.damage_buffer(0, 0, image.width as i32, image.height as i32);
                    frame.capture();
                    pending.buffer = Some((image, buffer));
                } else {
                    state.pending.remove(id);
                }
            }
            capture::Event::Stopped => {
                state.pending.remove(id);
            }
            _ => {}
        }
    }
}

impl Pending {
    fn allocate(
        &self,
        output: u64,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<Capture>,
    ) -> Option<(CaptureFrame, wl_buffer::WlBuffer)> {
        let (width, height) = self.size;
        if !self.argb || !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
            return None;
        }
        let stride = width * 4;
        let len = stride * height;
        // SAFETY: a nonnegative result is a newly owned descriptor.
        let fd = unsafe { libc::memfd_create(c"lock-output".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(len.into()).ok()?;
        let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();
        Some((
            CaptureFrame {
                output,
                width,
                height,
                file,
            },
            buffer,
        ))
    }
}

impl Dispatch<frame::ExtImageCopyCaptureFrameV1, u32> for Capture {
    fn event(
        state: &mut Self,
        _: &frame::ExtImageCopyCaptureFrameV1,
        event: frame::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(pending) = state.pending.get_mut(id) else {
            return;
        };
        match event {
            frame::Event::Transform { transform } => {
                pending.normal_transform = transform == WEnum::Value(wl_output::Transform::Normal)
            }
            frame::Event::Ready => {
                if let Some((image, _)) = pending.buffer.take()
                    && pending.normal_transform
                    && state.selected.contains_key(id)
                {
                    state.images.push(image);
                }
                state.pending.remove(id);
            }
            frame::Event::Failed { .. } => {
                state.pending.remove(id);
            }
            _ => {}
        }
    }
}

delegate_noop!(Capture: ignore source::HyprlandWorkspaceImageCaptureSourceManagerV1);
delegate_noop!(Capture: ignore copy::ExtImageCopyCaptureManagerV1);
delegate_noop!(Capture: ignore wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1);
delegate_noop!(Capture: ignore wl_output::WlOutput);
delegate_noop!(Capture: ignore wl_shm::WlShm);
delegate_noop!(Capture: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Capture: ignore wl_buffer::WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_or_recent_unlock_blocks_capture() {
        let now = Instant::now();
        assert!(!Gate::Locked.allows(now));
        assert!(!Gate::QuietSince(now).allows(now + QUIET - Duration::from_millis(1)));
        assert!(Gate::QuietSince(now).allows(now + QUIET));
    }

    #[test]
    fn cancellation_does_not_wait_for_socket_setup() {
        let worker = WorkerSocket::default();
        let slot = worker.socket.lock().unwrap();
        worker.cancel();
        drop(slot);
        let (socket, _) = UnixStream::pair().unwrap();
        assert!(worker.register(&socket).is_none());
    }
}
