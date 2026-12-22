//! A second invocation can dismiss the overview even without a shell daemon.
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    net::sockopt::socket_peercred,
    process::geteuid,
};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, ErrorKind},
    os::{
        fd::BorrowedFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    time::Instant,
};

/// Abstract sockets disappear on exit, including when a capture fails or is killed.
/// Only visible previews claim the output. A legacy --show is open-only.
pub(super) fn acquire(monitor: &str, toggle: bool) -> io::Result<Option<UnixListener>> {
    let mut hash = DefaultHasher::new();
    (
        geteuid(),
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE"),
        monitor,
    )
        .hash(&mut hash);
    let addr =
        SocketAddr::from_abstract_name(format!("mithshell.overview.{:016x}", hash.finish()))?;
    let listener = match UnixListener::bind_addr(&addr) {
        Ok(listener) => listener,
        Err(err) if err.kind() == ErrorKind::AddrInUse => {
            if !toggle {
                return Ok(None);
            }
            // Connecting is the entire request. The old owner may have just exited.
            match UnixStream::connect_addr(&addr) {
                Ok(peer) if socket_peercred(&peer)?.uid == geteuid() => return Ok(None),
                Ok(_) => return Err(ErrorKind::PermissionDenied.into()),
                Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
                    UnixListener::bind_addr(&addr)?
                }
                Err(err) => return Err(err),
            }
        }
        Err(err) => return Err(err),
    };
    listener.set_nonblocking(true)?;
    Ok(Some(listener))
}

#[derive(Debug, PartialEq)]
pub(super) enum Event {
    Wayland,
    Dismiss,
    Timeout,
}

/// Wake immediately on a toggle, even when every workspace is idle. Preserve
/// the original frame or capture deadline across interruptions.
pub(super) fn wait(
    wayland: BorrowedFd<'_>,
    listener: Option<&UnixListener>,
    deadline: Instant,
) -> io::Result<Event> {
    let mut wayland = PollFd::from_borrowed_fd(wayland, PollFlags::IN);
    let mut pair;
    let fds = if let Some(listener) = listener {
        pair = [wayland, PollFd::new(listener, PollFlags::IN)];
        &mut pair[..]
    } else {
        std::slice::from_mut(&mut wayland)
    };
    loop {
        let timeout =
            Timespec::try_from(deadline.saturating_duration_since(Instant::now())).unwrap();
        match poll(fds, Some(&timeout)) {
            Ok(0) => return Ok(Event::Timeout),
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(err.into()),
            Ok(_) => {}
        }
        if let Some(listener) = listener
            && fds[1].revents().contains(PollFlags::IN)
        {
            match listener.accept() {
                Ok((peer, _)) if socket_peercred(&peer)?.uid == geteuid() => {
                    return Ok(Event::Dismiss);
                }
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                Err(err) => return Err(err),
            }
        }
        if !fds[0].revents().is_empty() {
            return Ok(Event::Wayland);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::fd::AsFd};

    #[test]
    fn toggle_wakes_only_the_selected_output_and_releases_it_on_exit() {
        let name = format!("test-{}", std::process::id());
        let other = format!("{name}-other");
        let first = acquire(&name, true).unwrap().unwrap();
        let second = acquire(&other, false).unwrap().unwrap();
        let (idle, _peer) = UnixStream::pair().unwrap();
        let event = |listener| wait(idle.as_fd(), Some(listener), Instant::now()).unwrap();

        assert!(acquire(&name, false).unwrap().is_none());
        assert_eq!(event(&first), Event::Timeout);
        assert!(acquire(&name, true).unwrap().is_none());
        assert_eq!(event(&second), Event::Timeout);
        assert_eq!(event(&first), Event::Dismiss);
        assert_eq!(event(&first), Event::Timeout);
        drop(first);
        assert!(acquire(&name, true).unwrap().is_some());
    }

    #[test]
    fn probes_and_visible_previews_both_wake_for_wayland() {
        let name = format!("test-wayland-{}", std::process::id());
        let listener = acquire(&name, true).unwrap().unwrap();
        let (wayland, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(&[1]).unwrap();
        for listener in [None, Some(&listener)] {
            assert_eq!(
                wait(wayland.as_fd(), listener, Instant::now()).unwrap(),
                Event::Wayland
            );
        }
    }
}
