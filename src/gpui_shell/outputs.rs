//! Output names, IDs and layer capabilities all come from GPUI's live connection.

use std::{
    collections::HashMap,
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
};

use anyhow::{Context as _, Result, ensure};
use gpui::{
    App, BorrowAppContext, DisplayId, Global, Pixels, Size, layer_shell::KeyboardInteractivity,
};

use super::Shell;
use crate::config::ShellConfig;

pub(super) struct Outputs(u32);

impl Global for Outputs {}

impl Outputs {
    pub(super) fn observe(cx: &mut App, layer_shell_version: u32) {
        cx.set_global(Self(layer_shell_version));
        cx.observe_displays(|_, cx| {
            cx.global_mut::<Self>();
            cx.update_global::<Shell, _>(Shell::reconcile);
        })
        .detach();
        cx.update_global::<Shell, _>(Shell::reconcile);
    }

    pub(super) fn logical_size(display: DisplayId, cx: &App) -> Option<Size<Pixels>> {
        let size = cx.find_display(display)?.bounds().size;
        (size.width > Pixels::ZERO && size.height > Pixels::ZERO).then_some(size)
    }

    pub(super) fn island_keyboard(&self) -> KeyboardInteractivity {
        // OnDemand is a protocol error on layer-shell versions before 4.
        if self.0 >= 4 {
            KeyboardInteractivity::OnDemand
        } else {
            KeyboardInteractivity::None
        }
    }
}

pub(super) fn configured(
    config: &ShellConfig,
    cx: &App,
) -> HashMap<String, (DisplayId, Size<Pixels>)> {
    cx.displays()
        .into_iter()
        .filter_map(|display| {
            let name = display
                .connector_name()
                .filter(|name| !name.is_empty() && config.shows_on(name))?;
            let size = display.bounds().size;
            (size.width > Pixels::ZERO && size.height > Pixels::ZERO)
                .then(|| (name.to_owned(), (display.id(), size)))
        })
        .collect()
}

pub(super) fn verify_inherited_socket() -> Result<()> {
    let Some(value) = std::env::var_os("WAYLAND_SOCKET") else {
        return Ok(());
    };
    let fd = value
        .to_str()
        .context("invalid WAYLAND_SOCKET")?
        .parse()
        .context("invalid WAYLAND_SOCKET descriptor")?;
    let inherited = compositor_pid(fd).context("identify inherited Wayland compositor")?;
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
    // Only check the named peer. Never dispatch or obtain output data on this socket.
    let named =
        UnixStream::connect(&path).with_context(|| format!("cannot verify {}", path.display()))?;
    ensure!(
        compositor_pid(named.as_raw_fd())? == inherited,
        "WAYLAND_DISPLAY and inherited WAYLAND_SOCKET refer to different compositors"
    );
    Ok(())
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
