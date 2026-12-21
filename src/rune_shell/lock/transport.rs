//! The socket of Rune's own compositor connection, which Rune doesn't hand out. Recovery and the
//! logind bridge derive their trust from its kernel credentials, so an ambiguous one is an error.

use std::{
    fs,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::Path,
};

use anyhow::{Context as _, Result, ensure};

use crate::rune_shell::outputs::{self, Peer};

/// A duplicate of the connection's descriptor.
pub(super) fn connected() -> Result<OwnedFd> {
    find(&outputs::display_socket()?)
}

fn find(listener: &Path) -> Result<OwnedFd> {
    let inode = |path: &Path| fs::metadata(path).map(|m| (m.dev(), m.ino()));
    let wanted = inode(listener).with_context(|| format!("cannot read {}", listener.display()))?;
    let mut found: Option<(UnixStream, Peer)> = None;
    for entry in fs::read_dir("/proc/self/fd")? {
        let name = entry?.file_name();
        let Some(fd) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // Another thread may close or reuse the number, so only look at our own duplicate.
        let Some(socket) = duplicate(fd) else {
            continue;
        };
        let Ok(address) = socket.peer_addr() else {
            continue;
        };
        let matches = address
            .as_pathname()
            .is_some_and(|path| inode(path).is_ok_and(|found| found == wanted));
        if !matches {
            continue;
        }
        let peer =
            outputs::peer(socket.as_raw_fd()).context("unverified Wayland peer credentials")?;
        match &found {
            Some((_, first)) => ensure!(*first == peer, "ambiguous Wayland connection"),
            None => found = Some((socket, peer)),
        }
    }
    let (socket, _) = found.context("cannot find the Wayland connection")?;
    Ok(socket.into())
}

fn duplicate(fd: RawFd) -> Option<UnixStream> {
    // SAFETY: a nonnegative result is a newly owned descriptor; an invalid `fd` only fails.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    (copy >= 0).then(|| unsafe { UnixStream::from_raw_fd(copy) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn only_a_connection_to_the_named_listener_is_found() {
        let dir = std::env::temp_dir().join(format!("mithshell-transport-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (wanted, other) = (dir.join("wanted"), dir.join("other"));
        let _listeners = [&wanted, &other].map(|path| UnixListener::bind(path).unwrap());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&wanted, &link).unwrap();

        let _other = UnixStream::connect(&other).unwrap();
        assert!(find(&link).is_err());
        let _connection = UnixStream::connect(&wanted).unwrap();
        let found = UnixStream::from(find(&link).unwrap());
        let address = found.peer_addr().unwrap();
        assert_eq!(address.as_pathname(), Some(wanted.as_path()));
        fs::remove_dir_all(dir).unwrap();
    }
}
