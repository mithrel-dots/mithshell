//! Output names, IDs and logical sizes from Rune's live Wayland connection.

use std::{
    cell::Cell,
    collections::HashMap,
    io,
    os::{
        fd::{AsRawFd, RawFd},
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
    displays.iter().filter_map(output).collect()
}

/// The sharpest output's scale, for artwork that every output shares.
pub(super) fn max_scale() -> f32 {
    MAX_SCALE.get()
}

/// Fails early where Rune would wait forever: without layer-shell no island ever opens.
pub(super) fn verify_compositor() -> Result<()> {
    let display =
        PathBuf::from(std::env::var_os("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is not set")?);
    let path = if display.is_absolute() {
        display
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .context("expected absolute XDG_RUNTIME_DIR")?
            .join(display)
    };
    let named = UnixStream::connect(&path)
        .with_context(|| format!("cannot connect to {}", path.display()))?;
    // Rune takes over an inherited socket, so only look at its peer.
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

fn compositor_pid(fd: RawFd) -> io::Result<libc::pid_t> {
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
    if peer.pid <= 0 {
        return Err(io::Error::other("Wayland compositor PID is not visible"));
    }
    Ok(peer.pid)
}
