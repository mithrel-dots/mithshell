//! CLI-owned workspace capture and presentation. The daemon hosts the optional widget column.
use crate::{
    hyprland::query_json,
    state::{Workspace, WorkspaceRef},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs::File,
    os::{fd::AsFd, unix::fs::FileExt},
    time::{Duration, Instant},
};
use wayland_client::{
    self, Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1 as top, ext_foreign_toplevel_list_v1 as list,
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as Windows,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy,
        ext_image_copy_capture_session_v1 as session,
    },
    workspace::v1::client::{
        ext_workspace_group_handle_v1 as group, ext_workspace_handle_v1 as ws,
        ext_workspace_manager_v1 as manager,
    },
};
pub(crate) mod workspace_source {
    use super::wayland_client;
    use wayland_protocols::ext::{image_capture_source::v1::client::*, workspace::v1::client::*};

    mod __interfaces {
        use wayland_protocols::ext::{
            image_capture_source::v1::client::__interfaces::*,
            workspace::v1::client::__interfaces::*,
        };
        wayland_scanner::generate_interfaces!(
            "protocols/hyprland-workspace-image-capture-source-v1.xml"
        );
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "protocols/hyprland-workspace-image-capture-source-v1.xml"
    );
}
use workspace_source::hyprland_workspace_image_capture_source_manager_v1 as source;
type Workspaces = source::HyprlandWorkspaceImageCaptureSourceManagerV1;
type Handle = top::ExtForeignToplevelHandleV1;
type Output = wl_output::WlOutput;
type Shm = wl_shm::WlShm;
type Q = QueueHandle<State>;

#[derive(Deserialize)]
struct Monitor {
    id: i64,
    name: String,
    focused: bool,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f64,
    transform: i32,
    #[serde(rename = "activeWorkspace")]
    active: WorkspaceRef,
    #[serde(rename = "specialWorkspace")]
    special: WorkspaceRef,
}
#[derive(Clone, Deserialize)]
struct Client {
    monitor: i64,
    at: [i32; 2],
    size: [i32; 2],
    mapped: bool,
    hidden: bool,
    #[serde(default)]
    address: String,
    #[serde(default)]
    floating: bool,
    #[serde(default)]
    fullscreen: u8,
    /// Zero for the focused window, then the ones focused before it.
    #[serde(rename = "focusHistoryID", default)]
    history: i32,
    #[serde(rename = "stableId", default)]
    stable: String,
    class: String,
    title: String,
    workspace: WorkspaceRef,
}
impl Monitor {
    fn size(&self) -> (f64, f64) {
        let (w, h) = (
            f64::from(self.width) / self.scale,
            f64::from(self.height) / self.scale,
        );
        if self.transform % 2 == 0 {
            (w, h)
        } else {
            (h, w)
        }
    }

    fn place(&self, c: &Client) -> Rect {
        Rect {
            x: f64::from(c.at[0] - self.x),
            y: f64::from(c.at[1] - self.y),
            w: f64::from(c.size[0]),
            h: f64::from(c.size[1]),
        }
    }

    fn offscreen(&self, c: &Client) -> bool {
        let (w, h) = self.size();
        let r = self.place(c);
        r.x + r.w <= 0. || r.y + r.h <= 0. || r.x >= w || r.y >= h
    }
}

#[derive(Default)]
struct Window {
    id: String,
    class: String,
    title: String,
}
pub(crate) mod animation;
mod keyboard;
mod live;
mod navigation;
mod rows;
mod toggle;
mod wallpaper;
mod zoom;

use rows::{Rect, Row};

#[derive(Default)]
struct State {
    settings: crate::config::OverviewConfig,
    column_socket: Option<std::path::PathBuf>,
    motion: animation::Motion,
    live: live::Streams,
    /// Capture into shared memory instead of DMA-BUFs.
    use_shm: bool,
    /// Above, current and below.
    rows: [Option<Row>; 3],
    /// The window that Left and Right moved to, by its stable ID.
    selected: Option<String>,
    /// The addresses of windows that [`navigation::hold_still`] holds.
    still: Vec<String>,
    /// Windows came, went or changed size. Lay them out again at this time.
    stale: Option<Instant>,
    /// Closes without input until then.
    expires: Option<Instant>,
    input: keyboard::Input,
    toggle: Option<std::os::unix::net::UnixListener>,
    configured: Option<(i32, i32)>,
    tick: bool,
    workspaces: Vec<(ws::ExtWorkspaceHandleV1, String)>,
    windows: Vec<(Handle, Window)>,
    outputs: Vec<(Output, String)>,
    size: (u32, u32),
    argb: bool,
    done: bool,
    normal: bool,
    ready: bool,
    error: Option<String>,
}
/// Closing a window makes the others move and resize too. Wait for them to settle.
fn settled() -> Option<Instant> {
    Some(Instant::now() + Duration::from_millis(100))
}
delegate_noop!(State: ignore Workspaces);
delegate_noop!(State: ignore Windows);
delegate_noop!(State: ignore Source);
delegate_noop!(State: ignore copy::ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ignore Shm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);

delegate_noop!(State: ignore group::ExtWorkspaceGroupHandleV1);
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &Q,
    ) {
    }
}
impl Dispatch<manager::ExtWorkspaceManagerV1, ()> for State {
    wayland_client::event_created_child!(State,manager::ExtWorkspaceManagerV1,[
 manager::EVT_WORKSPACE_GROUP_OPCODE=>(group::ExtWorkspaceGroupHandleV1,()),
 manager::EVT_WORKSPACE_OPCODE=>(ws::ExtWorkspaceHandleV1,()),]);
    fn event(
        _: &mut Self,
        _: &manager::ExtWorkspaceManagerV1,
        _: manager::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
    }
}
impl Dispatch<ws::ExtWorkspaceHandleV1, ()> for State {
    fn event(
        s: &mut Self,
        p: &ws::ExtWorkspaceHandleV1,
        e: ws::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        match e {
            ws::Event::Name { name } => {
                s.workspaces.retain(|(h, _)| h != p);
                s.workspaces.push((p.clone(), name))
            }
            ws::Event::Removed => s.workspaces.retain(|(h, _)| h != p),
            _ => (),
        }
    }
}
impl Dispatch<Output, ()> for State {
    fn event(s: &mut Self, p: &Output, e: wl_output::Event, _: &(), _: &Connection, _: &Q) {
        if let wl_output::Event::Name { name } = e {
            s.outputs.push((p.clone(), name))
        }
    }
}
impl Dispatch<list::ExtForeignToplevelListV1, ()> for State {
    wayland_client::event_created_child!(State,list::ExtForeignToplevelListV1,[list::EVT_TOPLEVEL_OPCODE=>(Handle,()),]);
    fn event(
        s: &mut Self,
        _: &list::ExtForeignToplevelListV1,
        e: list::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        if let list::Event::Toplevel { toplevel } = e {
            s.windows.push((toplevel, Window::default()));
            s.stale = settled();
        }
    }
}
impl Dispatch<Handle, ()> for State {
    fn event(s: &mut Self, p: &Handle, e: top::Event, _: &(), _: &Connection, _: &Q) {
        let Some((_, w)) = s.windows.iter_mut().find(|(h, _)| h == p) else {
            return;
        };
        match e {
            top::Event::Identifier { identifier } => w.id = identifier,
            top::Event::AppId { app_id } => w.class = app_id,
            top::Event::Title { title } => w.title = title,
            top::Event::Closed => s.windows.retain(|(h, _)| h != p),
            _ => (),
        }
    }
}
impl Dispatch<session::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &session::ExtImageCopyCaptureSessionV1,
        e: session::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        match e {
            session::Event::BufferSize { width, height } => s.size = (width, height),
            session::Event::ShmFormat { format } => {
                s.argb |= format == WEnum::Value(wl_shm::Format::Argb8888)
            }
            session::Event::Done => s.done = true,
            session::Event::Stopped => s.error = Some("session stopped".into()),
            _ => (),
        }
    }
}
impl Dispatch<frame::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &frame::ExtImageCopyCaptureFrameV1,
        e: frame::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        match e {
            frame::Event::Transform { transform } => {
                s.normal = transform == WEnum::Value(wl_output::Transform::Normal)
            }
            frame::Event::Ready => s.ready = true,
            frame::Event::Failed { reason } => s.error = Some(format!("frame failed: {reason:?}")),
            _ => (),
        }
    }
}
fn buffer(shm: &Shm, q: &Q, w: u32, h: u32) -> Result<(File, wl_buffer::WlBuffer)> {
    ensure!(
        w > 0 && h > 0 && w <= 16384 && h <= 16384 && w * h <= 32 * 1024 * 1024,
        "unsupported size {w}x{h}"
    );
    let file = File::from(rustix::fs::memfd_create(
        "mithshell-overview",
        rustix::fs::MemfdFlags::CLOEXEC,
    )?);
    let len = w * h * 4;
    file.set_len(len.into())?;
    let pool = shm.create_pool(file.as_fd(), len as i32, q, ());
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        wl_shm::Format::Argb8888,
        q,
        (),
    );
    pool.destroy();
    Ok((file, buf))
}
type Queue = wayland_client::EventQueue<State>;
fn wait(queue: &mut Queue, s: &mut State, until: impl Fn(&State) -> bool) -> Result<()> {
    ensure!(
        wait_for(queue, s, Duration::from_millis(500), until)?,
        "capture timeout"
    );
    Ok(())
}

/// Whether it happened in time.
fn wait_for(
    queue: &mut Queue,
    s: &mut State,
    time: Duration,
    until: impl Fn(&State) -> bool,
) -> Result<bool> {
    let deadline = Instant::now() + time;
    loop {
        queue.dispatch_pending(s)?;
        if let Some(err) = s.error.take() {
            bail!("{err}")
        }
        if until(s) {
            return Ok(true);
        }
        if !read_events(queue, s, deadline)? {
            return Ok(false);
        }
    }
}

fn read_events(queue: &mut Queue, s: &mut State, deadline: Instant) -> Result<bool> {
    queue.flush()?;
    let Some(read) = queue.prepare_read() else {
        return Ok(true);
    };
    match toggle::wait(read.connection_fd(), s.toggle.as_ref(), deadline)? {
        toggle::Event::Timeout => return Ok(false),
        toggle::Event::Dismiss => s.input.dismiss = true,
        toggle::Event::Wayland => match read.read() {
            // Everything that arrived was for objects we destroyed already.
            Err(wayland_client::backend::WaylandError::Io(err))
                if err.kind() == std::io::ErrorKind::WouldBlock => {}
            result => drop(result?),
        },
    }
    Ok(true)
}

/// Capture once and print how it went.
fn probe(
    queue: &mut Queue,
    s: &mut State,
    shm: &Shm,
    copier: &copy::ExtImageCopyCaptureManagerV1,
    src: Source,
) -> Result<()> {
    let start = Instant::now();
    let q = &queue.handle();
    s.done = false;
    s.ready = false;
    s.normal = false;
    s.argb = false;
    s.size = (0, 0);
    let session = copier.create_session(&src, copy::Options::empty(), q, ());
    let result = (|| -> Result<_> {
        wait(queue, s, |s| s.done).context("constraints")?;
        ensure!(s.argb, "no ARGB8888 shm");
        let (w, h) = s.size;
        let (file, buf) = buffer(shm, q, w, h)?;
        let frame = session.create_frame(q, ());
        frame.attach_buffer(&buf);
        frame.damage_buffer(0, 0, w as i32, h as i32);
        frame.capture();
        let result = wait(queue, s, |s| s.ready).context("frame");
        frame.destroy();
        buf.destroy();
        result?;
        Ok((file, w, h))
    })();
    session.destroy();
    src.destroy();
    queue.flush()?;
    let (file, w, h) = result?;
    ensure!(s.normal, "unsupported transform");
    let ready = start.elapsed();
    let width = 640.min((w * 240 / h).max(1));
    let height = (h * width / w).clamp(1, 240);
    let mut row = vec![[0; 4]; w as usize];
    let mut points = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        file.read_exact_at(row.as_flattened_mut(), u64::from(y * h / height * w * 4))?;
        points.extend((0..width).map(|x| row[(x * w / width) as usize]));
    }
    let visible = points.iter().filter(|p| p[3] != 0).count();
    let varied = points.iter().any(|p| *p != points[0]);
    println!(
        "{w}x{h} shm={}KiB ready={ready:.1?} total={:.1?} coverage={}% varied={varied}",
        w * h / 256,
        start.elapsed(),
        visible * 100 / points.len()
    );
    Ok(())
}

/// Find out what the current workspace and its neighbors show, and where.
fn read_rows(
    s: &mut State,
    m: &Monitor,
    (spaces, current): &navigation::Destination,
) -> Result<()> {
    let clients: Vec<Client> = query_json("clients")?;
    s.rows = std::array::from_fn(|row| {
        let space = spaces.get((current + row).checked_sub(1)?)?;
        let known = |(_, name): &(_, String)| *name == space.workspace.name;
        s.workspaces.iter().find(|w| known(w))?;
        Some(Row::new(space, m, &clients))
    });
    ensure!(s.rows[1].is_some(), "missing center workspace handle");
    Ok(())
}

/// Before the current row's windows move behind the overview.
fn hold_still(s: &mut State, m: &Monitor, here: &navigation::Destination) -> Result<()> {
    let windows = s.rows[1].iter().flat_map(|row| &row.choices);
    let mut windows: Vec<_> = windows.map(|c| c.address.clone()).collect();
    windows.retain(|address| !s.still.contains(address));
    if windows.is_empty() {
        return Ok(());
    }
    navigation::hold_still(&windows)?;
    s.still.append(&mut windows);
    read_rows(s, m, here)
}

/// Capture the current workspace and its neighbors, keeping what is already captured.
/// `patient` waits a moment for the pictures of single windows, to lay everything out anew.
fn start_rows(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    shm: &Shm,
    m: &Monitor,
    here: &navigation::Destination,
    patient: bool,
) -> Result<()> {
    let q = &queue.handle();
    let copier: copy::ExtImageCopyCaptureManagerV1 = globals.bind(q, 1..=1, ())?;
    let source: Workspaces = globals.bind(q, 1..=1, ())?;
    let windows: Windows = globals.bind(q, 1..=1, ())?;
    if patient {
        s.stale = None;
    }
    read_rows(s, m, here)?;
    s.live.reconcile(&s.rows);
    for (i, row) in s.rows.iter().enumerate() {
        let Some(row) = row else { continue };
        for tile in row.tiles.iter().filter(|tile| tile.on_monitor) {
            if s.live.has(&row.workspace, &tile.window) {
                continue;
            }
            let src = if tile.window.is_empty() {
                let handle = s.workspaces.iter().find(|(_, n)| *n == row.workspace);
                let (handle, _) = handle.context("workspace removed")?;
                source.create_source(handle, source::CaptureMode::WindowsOnly, q, ())
            } else if let Some((handle, _)) = s.windows.iter().find(|(_, w)| w.id == tile.window) {
                windows.create_source(handle, q, ())
            } else {
                continue;
            };
            s.live.add(i, &row.workspace, &tile.window, src, &copier, q);
        }
    }
    source.destroy();
    windows.destroy();
    copier.destroy();
    live::prepare(globals, queue, s, shm, patient)
}

pub fn run(socket: Option<std::path::PathBuf>, args: crate::cli::OverviewArgs) -> Result<()> {
    let toggle = args.toggles();
    let show = toggle || args.show;
    let live = show || args.live || args.shm;
    let windows = args.windows;
    let monitors: Vec<Monitor> = query_json("monitors")?;
    let m = monitors
        .into_iter()
        .find(|m| args.monitor.as_ref().map_or(m.focused, |n| *n == m.name))
        .context("output unavailable")?;
    let mut s = State {
        use_shm: args.shm,
        ..Default::default()
    };
    s.live.quiet = toggle;
    if show {
        let Some(listener) = toggle::acquire(&m.name, toggle).context("overview toggle")? else {
            return Ok(());
        };
        s.toggle = Some(listener);
    }
    let here = navigation::here(&m.name)?;
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let q = &queue.handle();
    let shm: Shm = globals.bind(q, 1..=1, ())?;
    let _: manager::ExtWorkspaceManagerV1 = globals.bind(q, 1..=1, ())?;
    if live || windows {
        let _: list::ExtForeignToplevelListV1 = globals.bind(q, 1..=1, ())?;
    }
    if show {
        // The daemon may be using a custom config path. Standalone previews
        // still honor the default config without requiring a running daemon.
        let path = crate::ipc::socket_path(socket).ok();
        s.settings = path
            .as_deref()
            .and_then(|p| crate::ipc::overview_settings(p).ok())
            .or_else(|| {
                crate::config::config_path(None)
                    .and_then(|p| crate::config::AppConfig::load(&p))
                    .ok()
                    .map(|c| c.overview)
            })
            .unwrap_or_default();
        if s.settings.widgets {
            s.column_socket = path;
        }
        s.motion = animation::Motion::load(args.animations, &s.settings);
        keyboard::bind(&globals, q, &mut s)?;
        for g in globals.contents().clone_list() {
            if g.interface == Output::interface().name && g.version >= 4 {
                globals.registry().bind::<Output, _, _>(g.name, 4, q, ());
            }
        }
    }
    queue.roundtrip(&mut s)?;
    if live {
        start_rows(&globals, &mut queue, &mut s, &shm, &m, &here, true)?;
        if s.input.dismiss {
            return Ok(());
        }
        if show {
            let hold = Duration::from_secs(s.settings.idle_seconds.clamp(1, 600).into());
            zoom::display(
                &globals,
                &mut queue,
                &mut s,
                &m,
                here,
                hold,
                navigation::navigate,
            )?;
        } else {
            live::stream(
                &mut queue,
                &mut s,
                None,
                Duration::from_secs(5),
                navigation::navigate,
            )?;
        }
        return Ok(());
    }
    let copier: copy::ExtImageCopyCaptureManagerV1 = globals.bind(q, 1..=1, ())?;
    let source: Workspaces = globals.bind(q, 1..=1, ())?;
    let mut captured_current = false;
    let (spaces, current) = here;
    for (i, navigation::Space { workspace: w, .. }) in spaces.iter().enumerate() {
        let offset = i as isize - current as isize;
        if offset.abs() > 1 && w.windows == 0 {
            continue;
        }
        let active = w.name == m.active.name || w.name == m.special.name;
        print!(
            "{} {} windows={} ",
            m.name,
            if active { "active" } else { "inactive" },
            w.windows
        );
        let Some((handle, _)) = s.workspaces.iter().find(|(_, name)| name == &w.name) else {
            println!("no workspace handle");
            continue;
        };
        let src = source.create_source(handle, source::CaptureMode::WindowsOnly, q, ());
        if let Err(e) = probe(&mut queue, &mut s, &shm, &copier, src) {
            println!("{e:#}");
            queue.roundtrip(&mut s)?;
            s.error = None;
            continue;
        }
        captured_current |= offset == 0;
    }
    ensure!(captured_current, "current workspace capture failed");
    if windows {
        let manager: Windows = globals.bind(q, 1..=1, ())?;
        let mut clients: Vec<Client> = query_json("clients")?;
        clients.sort_by_key(|c| c.at[0]);
        for c in clients
            .iter()
            .filter(|c| c.monitor == m.id && c.mapped && !c.hidden)
            .take(16)
        {
            let off = m.offscreen(c);
            let active = c.workspace.matches(&m.active) || c.workspace.matches(&m.special);
            print!("window active={active} offscreen={off} ");
            let exact = s
                .windows
                .iter()
                .find(|(_, w)| !w.id.is_empty() && w.id == c.stable);
            let same = |w: &Window| w.class == c.class && w.title == c.title;
            let mut matches = s.windows.iter().filter(|(_, w)| same(w));
            let fallback = matches.next().filter(|_| {
                matches.next().is_none()
                    && clients
                        .iter()
                        .filter(|other| other.class == c.class && other.title == c.title)
                        .count()
                        == 1
            });
            let Some((handle, _)) = exact.or(fallback) else {
                println!("unmatched");
                continue;
            };
            print!(
                "match={} ",
                if exact.is_some() {
                    "id"
                } else {
                    "unique-class-title"
                }
            );
            let src = manager.create_source(handle, q, ());
            if let Err(e) = probe(&mut queue, &mut s, &shm, &copier, src) {
                println!("{e:#}");
                queue.roundtrip(&mut s)?;
                s.error = None;
            }
        }
    }
    Ok(())
}

use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_region::WlRegion, wl_surface::WlSurface,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore shell::ZwlrLayerShellV1);
impl Dispatch<layer::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        s: &mut Self,
        p: &layer::ZwlrLayerSurfaceV1,
        e: layer::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        match e {
            layer::Event::Configure {
                serial,
                width,
                height,
            } => {
                p.ack_configure(serial);
                s.configured = Some((width as i32, height as i32))
            }
            layer::Event::Closed => s.error = Some("overlay closed".into()),
            _ => (),
        }
    }
}
fn configure(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    name: &str,
) -> Result<(WlSurface, layer::ZwlrLayerSurfaceV1)> {
    let q = &queue.handle();
    let (output, _) = s
        .outputs
        .iter()
        .find(|(_, n)| n == name)
        .context("missing wl_output")?;
    let compositor: WlCompositor = globals.bind(q, 1..=4, ())?;
    let shell: shell::ZwlrLayerShellV1 = globals.bind(q, 1..=1, ())?;
    let surface = compositor.create_surface(q, ());
    let region = compositor.create_region(q, ());
    surface.set_input_region(Some(&region));
    region.destroy();
    let panel = shell.get_layer_surface(
        &surface,
        Some(output),
        shell::Layer::Overlay,
        "mithshell-overview".into(),
        q,
        (),
    );
    panel.set_anchor(layer::Anchor::all());
    panel.set_size(0, 0);
    panel.set_exclusive_zone(-1);
    panel.set_keyboard_interactivity(if s.input.enabled {
        layer::KeyboardInteractivity::Exclusive
    } else {
        layer::KeyboardInteractivity::None
    });
    surface.commit();
    wait(queue, s, |s| s.configured.is_some())?;
    Ok((surface, panel))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scaled_viewport_distinguishes_clipped_and_offscreen() {
        let mut m: Monitor = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "test", "focused": true,
            "x": 640, "y": -2160, "width": 3840, "height": 2160,
            "scale": 2, "transform": 0,
            "activeWorkspace": {"name": "10"}, "specialWorkspace": {"name": ""}
        }))
        .unwrap();
        let mut c: Client = serde_json::from_value(serde_json::json!({
            "monitor": 1, "at": [540, -2160], "size": [100, 100],
            "mapped": true, "hidden": false, "class": "", "title": "",
            "workspace": {"name": "10"}
        }))
        .unwrap();
        assert!(m.offscreen(&c));
        c.at[0] += 1;
        assert!(!m.offscreen(&c));
        c.at[0] = 2560;
        assert!(m.offscreen(&c));
        c.at[0] = 2559;
        assert!(!m.offscreen(&c));
        m.transform = 1;
        assert!(m.offscreen(&c));
    }
    #[test]
    #[ignore = "requires a running Wayland compositor with layer shell"]
    fn configure_without_mapping() -> Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let mut s = State::default();
        let g = globals
            .contents()
            .clone_list()
            .into_iter()
            .find(|g| g.interface == Output::interface().name && g.version >= 4)
            .context("no output")?;
        globals
            .registry()
            .bind::<Output, _, _>(g.name, 4, &queue.handle(), ());
        queue.roundtrip(&mut s)?;
        let name = s.outputs.first().context("missing output name")?.1.clone();
        keyboard::bind(&globals, &queue.handle(), &mut s)?;
        let (surface, panel) = configure(&globals, &mut queue, &mut s, &name)?;
        panel.destroy();
        surface.destroy();
        queue.roundtrip(&mut s)?;
        Ok(())
    }
}
