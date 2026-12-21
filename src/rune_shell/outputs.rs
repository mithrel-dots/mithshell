//! Output names, IDs and logical sizes from Rune's live Wayland connection.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
};

use anyhow::{Context as _, Result, ensure};
use rune::{Display, DisplayId};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry::{self, WlRegistry},
};

thread_local! {
    static MAX_SCALE: Cell<f32> = const { Cell::new(1.) };
    static ALL: RefCell<Vec<Display>> = const { RefCell::new(Vec::new()) };
}

/// One connected output: its Rune identity and logical size.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Output {
    pub id: DisplayId,
    pub size: (f32, f32),
}

fn output(display: &Display) -> Option<(String, Output)> {
    let name = display.name.clone().filter(|name| !name.is_empty())?;
    let size =
        [display.size.0, display.size.1].map(|side| (f64::from(side) / display.scale) as f32);
    (size[0] > 0. && size[1] > 0.).then_some((
        name,
        Output {
            id: display.id.clone()?,
            size: (size[0], size[1]),
        },
    ))
}

pub(super) fn connected(displays: &[Display]) -> HashMap<String, Output> {
    let scale = displays.iter().map(|display| display.scale as f32);
    MAX_SCALE.set(scale.fold(1., f32::max));
    log::debug!("displays: {displays:?}");
    ALL.set(displays.to_vec());
    displays.iter().filter_map(output).collect()
}

/// Every output at the last change, including ones without a name or size.
pub(super) fn all() -> Vec<Display> {
    ALL.with_borrow(Vec::clone)
}

/// The sharpest output's scale, for artwork that every output shares.
pub(super) fn max_scale() -> f32 {
    MAX_SCALE.get()
}

/// Fails early where Rune would wait forever: without layer-shell no island ever opens.
///
/// Also checks an inherited `WAYLAND_SOCKET`, then retires it for `WAYLAND_DISPLAY`: Rune's event
/// loop and its GPU probe connect at the same time, and would take the one descriptor from each other.
pub(super) fn verify_compositor() -> Result<()> {
    let path = display_socket()?;
    let named = UnixStream::connect(&path)
        .with_context(|| format!("cannot connect to {}", path.display()))?;
    if let Some(value) = std::env::var_os("WAYLAND_SOCKET") {
        let fd = value
            .to_str()
            .context("invalid WAYLAND_SOCKET")?
            .parse()
            .context("invalid WAYLAND_SOCKET descriptor")?;
        let inherited = compositor_pid(fd).context("identify inherited Wayland compositor")?;
        ensure!(
            compositor_pid(named.as_raw_fd())? == inherited,
            "WAYLAND_DISPLAY and inherited WAYLAND_SOCKET refer to different compositors"
        );
        // SAFETY: no other thread runs yet, and nothing else owns this socket.
        unsafe {
            std::env::remove_var("WAYLAND_SOCKET");
            drop(OwnedFd::from_raw_fd(fd));
        }
    }
    let (globals, _) = registry_queue_init::<Registry>(&Connection::from_socket(named)?)?;
    ensure!(
        globals
            .contents()
            .with_list(|list| list.iter().any(|g| g.interface == "zwlr_layer_shell_v1")),
        "Wayland compositor does not support zwlr_layer_shell_v1; cannot create islands"
    );
    Ok(())
}

struct Registry;

impl Dispatch<WlRegistry, GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// The listening socket `WAYLAND_DISPLAY` names.
pub(super) fn display_socket() -> Result<PathBuf> {
    let display =
        PathBuf::from(std::env::var_os("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is not set")?);
    if display.is_absolute() {
        return Ok(display);
    }
    Ok(std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .context("expected absolute XDG_RUNTIME_DIR")?
        .join(display))
}

fn compositor_pid(fd: RawFd) -> io::Result<libc::pid_t> {
    let (pid, ..) = peer(fd)?;
    if pid <= 0 {
        return Err(io::Error::other("Wayland compositor PID is not visible"));
    }
    Ok(pid)
}

/// A socket peer's process, user and group. The process is 0 when a PID namespace hides it.
pub(super) type Peer = (libc::pid_t, libc::uid_t, libc::gid_t);

pub(super) fn peer(fd: RawFd) -> io::Result<Peer> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of_val(&peer) as libc::socklen_t;
    // SAFETY: getsockopt validates the supplied fd and fills at most len bytes.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut len,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of_val(&peer) {
        return Err(io::Error::other("short peer credentials"));
    }
    Ok((peer.pid, peer.uid, peer.gid))
}
