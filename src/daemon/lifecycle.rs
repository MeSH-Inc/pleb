//! Daemon election and ownership shared between the client and listener.

use std::fs::{File, Metadata, TryLockError};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::protocol::LOCK_NAME;
use crate::anchored_file::{
    ensure_private_directory_fd, open_at, open_state_directory, owned_by_current_user,
    PRIVATE_FILE_FLAGS,
};

pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const START_LOCK: &str = "daemon.start.lock";

fn open_lock(root: &Path, name: &str) -> Result<File> {
    let dir = ensure_private_directory_fd(root)?;
    let name = std::ffi::CString::new(name)?;
    let flags = PRIVATE_FILE_FLAGS | libc::O_RDWR;
    let lock = match open_at(&dir, &name, flags | libc::O_CREAT, 0o600) {
        // Two simultaneous creators can race during lookup on macOS.
        Err(err) if err.kind() == io::ErrorKind::NotFound => open_at(&dir, &name, flags, 0)?,
        result => result?,
    };
    let meta = lock.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || !owned_by_current_user(&meta) {
        bail!("refusing insecure daemon lock file");
    }
    // Older clients may have created a 0644 lock. Tighten only an owned,
    // single-link regular inode, never a symlink or another file's alias.
    if meta.mode() & 0o7777 != 0o600 {
        lock.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(lock)
}

pub(super) fn daemon_lock(root: &Path) -> Result<File> {
    open_lock(root, LOCK_NAME).context("failed to open daemon lock file")
}

fn try_exclusive(file: File) -> Result<Option<File>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Both elections use durable lock inodes. Never remove either lock when a
/// contender exits, or a waiting process could acquire a different inode.
pub(super) fn elect_launcher(root: &Path) -> Result<Option<File>> {
    try_exclusive(open_lock(root, START_LOCK)?)
}

pub(crate) fn try_acquire_daemon_lock(root: &Path) -> Result<Option<File>> {
    try_exclusive(daemon_lock(root)?)
}

pub(super) fn daemon_lease_held(root: &Path) -> Result<bool> {
    let opened = open_state_directory(root)
        .and_then(|dir| open_at(&dir, c"daemon.lock", libc::O_RDONLY | PRIVATE_FILE_FLAGS, 0));
    let file = match opened {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owned_by_current_user(&metadata) || metadata.nlink() != 1 {
        bail!("refusing insecure daemon lock file");
    }
    Ok(try_exclusive(file)?.is_none())
}

pub(super) struct SocketCleanupGuard {
    path: PathBuf,
    ownership: Metadata,
}

impl SocketCleanupGuard {
    pub(super) fn new(path: &Path) -> Result<Self> {
        let ownership = std::fs::symlink_metadata(path)?;
        if !ownership.file_type().is_socket() || !owned_by_current_user(&ownership) {
            bail!("daemon socket changed during binding");
        }
        Ok(Self {
            path: path.to_path_buf(),
            ownership,
        })
    }
}

fn remove_if_unchanged(path: &Path, ownership: &Metadata) {
    if std::fs::symlink_metadata(path).is_ok_and(|current| {
        current.dev() == ownership.dev()
            && current.ino() == ownership.ino()
            && current.file_type() == ownership.file_type()
            && owned_by_current_user(&current)
    }) {
        let _ = std::fs::remove_file(path);
    }
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        remove_if_unchanged(&self.path, &self.ownership);
    }
}

/// Retire a previous renderer daemon only when its socket and lock are ours.
/// A live lock, unanswered request or unrelated entry must survive cleanup.
pub async fn stop_legacy_cef_daemon(state_dir: &Path) {
    let socket = state_dir.join("cef.sock");
    let lock_path = state_dir.join("cef.lock");
    let metadata = match std::fs::symlink_metadata(&socket) {
        Ok(meta)
            if owned_by_current_user(&meta)
                && meta.nlink() == 1
                && (meta.file_type().is_socket() || meta.is_file() && meta.len() == 0) =>
        {
            Some(meta)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        _ => return,
    };
    if metadata
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_socket())
    {
        let stop = async {
            let mut stream = UnixStream::connect(&socket).await?;
            if stream.peer_cred()?.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            stream.write_all(b"{\"op\":\"shutdown\"}\n").await?;
            let mut buf = [0; 256];
            stream.read(&mut buf).await
        };
        match tokio::time::timeout(Duration::from_millis(500), stop).await {
            Ok(Ok(_)) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                while socket.exists() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                if socket.exists() {
                    return;
                }
            }
            Ok(Err(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            _ => return,
        }
    }
    let Ok(dir) = open_state_directory(state_dir) else {
        return;
    };
    let lock = match open_at(&dir, c"cef.lock", libc::O_RDONLY | PRIVATE_FILE_FLAGS, 0) {
        Ok(file) => {
            let Ok(meta) = file.metadata() else {
                return;
            };
            if !meta.is_file()
                || meta.len() != 0
                || meta.nlink() != 1
                || !owned_by_current_user(&meta)
                || file.try_lock().is_err()
            {
                return;
            }
            Some((file, meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    if let Some(meta) = metadata {
        remove_if_unchanged(&socket, &meta);
    }
    if let Some((_guard, meta)) = lock {
        remove_if_unchanged(&lock_path, &meta);
    }
}
