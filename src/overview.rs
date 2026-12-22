//! CLI-owned workspace capture and presentation. The daemon hosts the optional widget column.
use crate::{
    hyprland::query_json,
    state::{Workspace, WorkspaceRef},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs::File,
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::FileExt,
    },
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
mod workspace_source {
    use super::wayland_client;
    use wayland_protocols::ext::{image_capture_source::v1::client::*, workspace::v1::client::*};

    mod __interfaces {
        use wayland_protocols::ext::{
            image_capture_source::v1::client::__interfaces::*,
            workspace::v1::client::__interfaces::*,
        };
        wayland_scanner::generate_interfaces!(
            "vendor/gpui-linux-gpui-unofficial/src/linux/wayland/client/hyprland-workspace-image-capture-source-v1.xml"
        );
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!(
        "vendor/gpui-linux-gpui-unofficial/src/linux/wayland/client/hyprland-workspace-image-capture-source-v1.xml"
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
#[derive(Deserialize)]
struct Client {
    monitor: i64,
    at: [i32; 2],
    size: [i32; 2],
    mapped: bool,
    hidden: bool,
    #[serde(rename = "stableId", default)]
    stable: String,
    class: String,
    title: String,
    workspace: WorkspaceRef,
}
impl Monitor {
    fn offscreen(&self, c: &Client) -> bool {
        let (w, h) = if self.transform % 2 == 0 {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let [x, y] = c.at;
        x + c.size[0] <= self.x
            || y + c.size[1] <= self.y
            || f64::from(x - self.x) >= w as f64 / self.scale
            || f64::from(y - self.y) >= h as f64 / self.scale
    }
}
#[derive(Default)]
struct Window {
    id: String,
    class: String,
    title: String,
}
mod animation;
mod keyboard;
mod live;
mod navigation;
mod wallpaper;

#[derive(Default)]
struct State {
    settings: crate::config::OverviewConfig,
    column_socket: Option<std::path::PathBuf>,
    motion: animation::Motion,
    live: live::Streams,
    input: keyboard::Input,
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
            s.windows.push((toplevel, Window::default()))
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
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        queue.dispatch_pending(s)?;
        if let Some(err) = s.error.take() {
            bail!("{err}")
        }
        if until(s) {
            return Ok(());
        }
        queue.flush()?;
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        ensure!(readable(read.connection_fd(), deadline)?, "capture timeout");
        read.read()?;
    }
}

// Both the frame scheduler and the initial capture wait on the Wayland socket.
// An interrupted poll must not restart the deadline or fail the capture.
fn readable(fd: std::os::fd::BorrowedFd<'_>, deadline: Instant) -> std::io::Result<bool> {
    let mut pollfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let ms = (remaining.as_secs_f64() * 1000.).ceil() as i32;
        // SAFETY: fd stays borrowed for the call and pollfd is the only entry.
        let result = unsafe { libc::poll(&raw mut pollfd, 1, ms) };
        if result >= 0 {
            return Ok(result > 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

struct Thumbnail {
    special: bool,
    height: usize,
    original: Option<wl_buffer::WlBuffer>,
    width: usize,
    pixels: Vec<u8>,
}
fn capture(
    queue: &mut Queue,
    s: &mut State,
    shm: &Shm,
    copier: &copy::ExtImageCopyCaptureManagerV1,
    src: Source,
    keep: bool,
) -> Result<Thumbnail> {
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
        let original = if keep && result.is_ok() {
            Some(buf)
        } else {
            buf.destroy();
            None
        };
        result?;
        Ok((file, w, h, original))
    })();
    session.destroy();
    src.destroy();
    queue.flush()?;
    let (file, w, h, original) = result?;
    ensure!(s.normal, "unsupported transform");
    let ready = start.elapsed();
    let width = 640.min((w * 240 / h).max(1));
    let height = (h * width / w).clamp(1, 240);
    let mut row = vec![0; w as usize * 4];
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        file.read_exact_at(&mut row, u64::from(y * h / height * w * 4))?;
        for x in 0..width {
            let i = (x * w / width * 4) as usize;
            pixels.extend_from_slice(&row[i..i + 4]);
        }
    }
    let visible = pixels.chunks_exact(4).filter(|p| p[3] != 0).count();
    let varied = pixels.chunks_exact(4).any(|p| p != &pixels[..4]);
    println!(
        "{w}x{h} shm={}KiB ready={ready:.1?} total={:.1?} coverage={}% varied={varied}",
        w * h / 256,
        start.elapsed(),
        visible * 100 / (pixels.len() / 4)
    );
    Ok(Thumbnail {
        special: false,
        height: height as usize,
        original,
        width: width as usize,
        pixels,
    })
}
fn start_rows(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    shm: &Shm,
    spaces: &[Workspace],
    current: usize,
    use_shm: bool,
) -> Result<()> {
    let q = &queue.handle();
    let copier: copy::ExtImageCopyCaptureManagerV1 = globals.bind(q, 1..=1, ())?;
    let source: Workspaces = globals.bind(q, 1..=1, ())?;
    s.live.reconcile(spaces, current);
    for (i, w) in spaces.iter().enumerate() {
        let row = i as isize - current as isize + 1;
        if !(0..3).contains(&row) || s.live.has_row(row as usize) {
            continue;
        }
        let Some((handle, _)) = s.workspaces.iter().find(|(_, name)| name == &w.name) else {
            ensure!(i != current, "missing center workspace handle");
            continue;
        };
        let src = source.create_source(handle, source::CaptureMode::WindowsOnly, q, ());
        s.live.add(row as usize, &w.name, src, &copier, q);
    }
    source.destroy();
    copier.destroy();
    live::prepare(globals, queue, s, shm, use_shm)
}

pub fn run(
    socket: Option<std::path::PathBuf>,
    monitor: Option<String>,
    show: bool,
    windows: bool,
    live: bool,
    use_shm: bool,
    animations: Option<crate::config::OverviewAnimations>,
) -> Result<()> {
    let monitors: Vec<Monitor> = query_json("monitors")?;
    let m = monitors
        .into_iter()
        .find(|m| monitor.as_ref().map_or(m.focused, |n| *n == m.name))
        .context("output unavailable")?;
    let mut spaces: Vec<Workspace> = query_json("workspaces")?;
    spaces.retain(|w| w.monitor == m.name);
    spaces.sort_by_key(|w| w.id);
    let focus = if m.special.name.is_empty() {
        &m.active
    } else {
        &m.special
    };
    let current = spaces
        .iter()
        .position(|w| w.name == focus.name)
        .context("active workspace missing")?;
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let q = &queue.handle();
    let mut s = State::default();
    let shm: Shm = globals.bind(q, 1..=1, ())?;
    let _: manager::ExtWorkspaceManagerV1 = globals.bind(q, 1..=1, ())?;
    if windows {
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
        s.motion = animation::Motion::load(animations, &s.settings);
        keyboard::bind(&globals, q, &mut s)?;
        for g in globals.contents().clone_list() {
            if g.interface == Output::interface().name && g.version >= 4 {
                globals.registry().bind::<Output, _, _>(g.name, 4, q, ());
            }
        }
    }
    queue.roundtrip(&mut s)?;
    if live {
        start_rows(
            &globals, &mut queue, &mut s, &shm, &spaces, current, use_shm,
        )?;
        if show {
            let rows = s.live.rows();
            display(&globals, &mut queue, &mut s, &shm, &m.name, rows, vec![])?;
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
    let mut rows: [Option<Thumbnail>; 3] = Default::default();
    let mut columns = vec![];
    let mut captured_current = false;
    for (i, w) in spaces.iter().enumerate() {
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
        let mut thumb = match capture(&mut queue, &mut s, &shm, &copier, src, show && offset == 0) {
            Ok(t) => t,
            Err(e) => {
                println!("{e:#}");
                queue.roundtrip(&mut s)?;
                s.error = None;
                continue;
            }
        };
        captured_current |= offset == 0;
        if show && offset.abs() <= 1 {
            thumb.special = w.name.starts_with("special:");
            rows[(offset + 1) as usize] = Some(thumb)
        }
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
            let slot = columns.len();
            if show {
                columns.push(None);
            }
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
            let thumb = match capture(&mut queue, &mut s, &shm, &copier, src, false) {
                Ok(t) => t,
                Err(e) => {
                    println!("{e:#}");
                    queue.roundtrip(&mut s)?;
                    s.error = None;
                    continue;
                }
            };
            if show {
                columns[slot] = Some(thumb);
            }
        }
    }
    if show {
        display(&globals, &mut queue, &mut s, &shm, &m.name, rows, columns)?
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
const WIDTH: usize = 704;
const ROW: usize = 264;
fn paint(canvas: &mut [u8], thumb: &Thumbnail, left: usize, top: usize, w: usize, h: usize) {
    let height = thumb.height;
    let scale = (w as f64 / thumb.width as f64).min(h as f64 / height as f64);
    let dw = (thumb.width as f64 * scale) as usize;
    let dh = (height as f64 * scale) as usize;
    for y in 0..dh {
        for x in 0..dw {
            let src = (y * height / dh * thumb.width + x * thumb.width / dw) * 4;
            let dst = ((top + (h - dh) / 2 + y) * WIDTH + left + (w - dw) / 2 + x) * 4;
            let pixel = &thumb.pixels[src..src + 4];
            // wl_shm ARGB is premultiplied. Composite over the row background.
            for i in 0..4 {
                canvas[dst + i] = pixel[i].saturating_add(
                    (u16::from(canvas[dst + i]) * u16::from(255 - pixel[3]) / 255) as u8,
                );
            }
        }
    }
}
// Anchor at the middle row. A fixed stride hides both neighbors on 32:9.
fn row_top(row: usize, height: usize, strip: bool) -> usize {
    let stride = if strip {
        ROW
    } else {
        height + (height / 24).max(3)
    };
    3 * ROW / 2 - height / 2 + row * stride - stride
}
fn compose(
    rows: &[Option<Thumbnail>; 3],
    columns: &[Option<Thumbnail>],
    highlight_special: bool,
) -> Vec<u8> {
    let height = 3 * ROW + if columns.is_empty() { 0 } else { 136 };
    let mut canvas = vec![0u8; WIDTH * height * 4];
    for (i, row) in rows.iter().enumerate() {
        let Some(t) = row else { continue };
        let left = WIDTH / 2 - t.width / 2;
        let top = row_top(i, t.height, !columns.is_empty());
        let special = highlight_special && t.special;
        // Premultiplied BGRA, matching the existing one-pixel row outlines.
        let amber = if i == 1 {
            [85, 193, 255, 255]
        } else {
            [58, 137, 190, 200]
        };
        for y in top - 1..top + t.height + 1 {
            for x in left - 1..left + t.width + 1 {
                let k = (y * WIDTH + x) * 4;
                let edge = x < left || x >= left + t.width || y < top || y >= top + t.height;
                let color = if special && edge {
                    amber
                } else if edge && i == 1 {
                    [143, 128, 71, 152]
                } else if edge {
                    [48, 44, 39, 104]
                } else {
                    [17, 14, 12, 105]
                };
                canvas[k..k + 4].copy_from_slice(&color);
            }
        }
        if special {
            // Mirror the diamond tabs so either clipped neighbor is identifiable.
            for cy in [top + t.height / 12, top + t.height - t.height / 12] {
                let cx = left + t.width + 8;
                for y in cy.saturating_sub(6)..=(cy + 6).min(height - 1) {
                    for x in cx - 6..=cx + 6 {
                        let d = x.abs_diff(cx) + y.abs_diff(cy);
                        if d <= 6 {
                            let k = (y * WIDTH + x) * 4;
                            canvas[k..k + 4].copy_from_slice(if d <= 2 {
                                &[22, 24, 32, 255]
                            } else {
                                &amber
                            });
                        }
                    }
                }
            }
        }
        // The zooming workspace is a separate full-resolution surface.
        if t.original.is_none() {
            paint(&mut canvas, t, left, top, t.width, t.height);
        }
    }
    if !columns.is_empty() {
        let w = (WIDTH - 24) / columns.len();
        for (i, t) in columns.iter().enumerate() {
            if let Some(t) = t {
                paint(&mut canvas, t, 14 + w * i, 3 * ROW + 4, w - 4, 120);
            } else {
                for y in 3 * ROW + 44..3 * ROW + 84 {
                    for x in 14 + w * i..10 + w * (i + 1) {
                        let k = (y * WIDTH + x) * 4;
                        canvas[k..k + 4].copy_from_slice(&[66, 55, 49, 255]);
                    }
                }
            }
        }
    }
    canvas
}
mod zoom;
use zoom::display;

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
    fn special_outline_and_diamonds_follow_the_row_and_can_be_disabled() {
        for row in 0..3 {
            let mut rows = [None, None, None];
            rows[row] = Some(Thumbnail {
                special: true,
                height: 180,
                width: 640,
                original: None,
                pixels: vec![0; 640 * 180 * 4],
            });
            let highlighted = compose(&rows, &[], true);
            let plain = compose(&rows, &[], false);
            let top = row_top(row, 180, false);
            for (x, y) in [
                (WIDTH / 2, top - 1),
                (WIDTH / 2 + 328, top + 15),
                (WIDTH / 2 + 328, top + 165),
            ] {
                let offset = (y * WIDTH + x) * 4;
                assert_ne!(highlighted[offset..offset + 4], plain[offset..offset + 4]);
            }
            rows[row].as_mut().unwrap().special = false;
            assert!(compose(&rows, &[], true) == plain);
        }
    }

    #[test]
    fn preview_centers_current_and_preserves_missing_columns() {
        let t = || {
            Some(Thumbnail {
                special: false,
                height: 1,
                original: None,
                width: 1,
                pixels: vec![10, 20, 30, 255],
            })
        };
        let canvas = compose(&[None, t(), None], &[None, t()], true);
        let pixel = |x: usize, y: usize| {
            let i = (y * WIDTH + x) * 4;
            &canvas[i..i + 4]
        };
        assert_eq!(pixel(WIDTH / 2, ROW + ROW / 2), [10, 20, 30, 255]);
        assert_eq!(pixel(180, 3 * ROW + 64), [66, 55, 49, 255]);
        assert_eq!(pixel(520, 3 * ROW + 64), [10, 20, 30, 255]);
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
