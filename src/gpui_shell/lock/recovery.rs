//! A crash must not make a replacement daemon dispatch protected actions.
//! This marker can only require a lock; it is never an unlock credential.
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::ErrorKind,
    os::fd::{AsRawFd, OwnedFd},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};

pub(super) struct RecoveryIntent(PathBuf);

impl RecoveryIntent {
    pub(super) fn for_transport(socket: OwnedFd) -> Result<Self> {
        let socket = UnixStream::from(socket);
        let mut peer = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        // SAFETY: getsockopt writes to initialized, correctly sized output buffers.
        let uid = unsafe { libc::geteuid() };
        let mut len = size_of_val(&peer) as libc::socklen_t;
        ensure!(
            unsafe {
                libc::getsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&raw mut peer).cast(),
                    &mut len,
                )
            } == 0
                && len as usize == size_of_val(&peer)
                && peer.uid == uid,
            "unverified Wayland peer credentials"
        );
        let peer_addr = socket.peer_addr()?;
        let path = peer_addr
            .as_pathname()
            .context("Wayland peer has no named socket")?;
        let metadata = fs::metadata(path)?;
        use std::os::unix::fs::FileTypeExt as _;
        ensure!(
            metadata.file_type().is_socket() && metadata.uid() == uid,
            "unverified Wayland listening socket"
        );
        let dir = crate::config::runtime_dir()?;
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        for directory in [dir.parent().context("invalid runtime path")?, dir.as_path()] {
            let m = fs::symlink_metadata(directory)?;
            ensure!(
                m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0,
                "untrusted lock recovery directory"
            );
        }
        // The runtime directory is per boot. A named listening socket's
        // inode scopes the marker even when a PID namespace hides its peer PID.
        // This is only a reason to block; it cannot establish login1 authority.
        Ok(Self(dir.join(format!(
            "lock-{}-{}",
            metadata.dev(),
            metadata.ino()
        ))))
    }

    pub(super) fn pending(&self) -> Result<bool> {
        match fs::symlink_metadata(&self.0) {
            Ok(m) => {
                ensure!(m.is_file(), "invalid lock recovery marker");
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn arm(&self) -> Result<()> {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.0)
        {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && self.pending()? => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn claim(&self) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.0.with_extension("claim"))?;
        ensure!(file.metadata()?.is_file(), "invalid lock recovery claim");
        // SAFETY: the live file descriptor stays owned by this claim.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("another daemon holds the lock recovery claim");
        }
        Ok(file)
    }

    pub(super) fn released(&self) -> Result<()> {
        match fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
