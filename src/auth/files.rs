//! Anchor a credential transaction, including its lock, to one directory FD.
//! Paths in errors are diagnostic only. Reads, replacement, cleanup and sync
//! never traverse the caller's pathname again.

use std::ffi::{CStr, CString};
use std::fs::{File, TryLockError};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::{ZeroizingBytes, CREDENTIALS_FILE_NAME, CREDENTIALS_LOCK_NAME, VAULT_FILE_NAME};
use crate::anchored_file::{
    ensure_private_directory_fd_synced, is_private_regular_file, open_at, open_state_directory,
    owned_by_current_user, DIRECTORY_FLAGS, PRIVATE_FILE_FLAGS,
};
use crate::fs_private::HeldLock;

// Includes the encrypted envelope and space for unknown legacy entries.
const MAX_STORED_BYTES: usize = 1024 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy)]
pub(super) enum Record {
    File,
    Vault,
}

impl Record {
    fn name(self) -> &'static str {
        match self {
            Self::File => CREDENTIALS_FILE_NAME,
            Self::Vault => VAULT_FILE_NAME,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Access {
    Preview,
    Read,
    Write,
}

pub(super) struct CredentialDirectory<'a> {
    root: &'a Path,
    dir: File,
    _lock: Option<HeldLock>,
    access: Access,
    #[cfg(test)]
    pub(super) fail_flush: std::cell::Cell<bool>,
}

impl<'a> CredentialDirectory<'a> {
    pub(super) fn create(root: &'a Path) -> Result<Self> {
        Self::open(
            root,
            ensure_private_directory_fd_synced(root)
                .context("opening the credentials directory")?,
            Access::Write,
        )
    }

    pub(super) fn existing(root: &'a Path, access: Access) -> Result<Option<Self>> {
        let dir = match open_state_directory(root) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let metadata = dir.metadata()?;
        if !owned_by_current_user(&metadata) || metadata.mode() & 0o077 != 0 {
            bail!(
                "refusing credentials directory {} with insecure permissions or ownership",
                root.display()
            );
        }
        Self::open(root, dir, access).map(Some)
    }

    fn open(root: &'a Path, dir: File, access: Access) -> Result<Self> {
        // Dry runs may see a missing lock and must not create any state.
        let name = CString::new(CREDENTIALS_LOCK_NAME)?;
        let flags = PRIVATE_FILE_FLAGS
            | match access {
                Access::Preview => libc::O_RDONLY,
                _ => libc::O_RDWR,
            };
        let open_existing = || open_at(&dir, &name, flags, 0);
        let opened = match open_existing() {
            Err(err) if err.kind() == io::ErrorKind::NotFound && access != Access::Preview => {
                // A concurrent first writer can create the lock while openat
                // is resolving it. On macOS that race can surface as ENOENT.
                // Reopen the winner's inode without creating a second one.
                match open_at(&dir, &name, flags | libc::O_CREAT | libc::O_EXCL, 0o600) {
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                        ) =>
                    {
                        open_existing()
                    }
                    result => result,
                }
            }
            result => result,
        };
        let lock = match opened {
            Ok(lock) => {
                if !is_private_regular_file(
                    &lock.metadata().context("checking the credentials lock")?,
                ) {
                    bail!("refusing insecure credentials lock");
                }
                let start = Instant::now();
                loop {
                    let attempt = if access == Access::Write {
                        lock.try_lock()
                    } else {
                        lock.try_lock_shared()
                    };
                    match attempt {
                        Ok(()) => break,
                        Err(TryLockError::WouldBlock) if start.elapsed() < LOCK_TIMEOUT => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(TryLockError::WouldBlock) => bail!("credentials lock timed out"),
                        Err(TryLockError::Error(err)) => bail!("locking credentials: {err}"),
                    }
                }
                Some(HeldLock(lock))
            }
            Err(err) if access == Access::Preview && err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => bail!("opening the credentials lock: {err}"),
        };
        let directory = Self {
            root,
            dir,
            _lock: lock,
            access,
            #[cfg(test)]
            fail_flush: std::cell::Cell::new(false),
        };
        if access == Access::Write {
            directory.cleanup_temps();
        }
        Ok(directory)
    }

    pub(super) fn diagnostic_path(&self, record: Record) -> PathBuf {
        self.root.join(record.name())
    }

    pub(super) fn read(&self, record: Record) -> Result<Option<ZeroizingBytes>> {
        let name = record.name();
        let file = match open_at(
            &self.dir,
            &CString::new(name)?,
            libc::O_RDONLY | PRIVATE_FILE_FLAGS,
            0,
        ) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => bail!("failed to open credentials file {name}: {err}"),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("refusing to read credentials from non-regular file {name}");
        }
        if !is_private_regular_file(&meta) {
            bail!("refusing to read {name} with insecure permissions, ownership or link count");
        }
        if meta.len() > MAX_STORED_BYTES as u64 {
            bail!("credentials file {name} exceeds the storage limit");
        }
        let mut bytes = ZeroizingBytes(Vec::with_capacity(meta.len() as usize + 1));
        file.take(MAX_STORED_BYTES as u64 + 1)
            .read_to_end(&mut bytes.0)?;
        if bytes.0.len() as u64 != meta.len() {
            bail!("credentials file {name} changed while reading");
        }
        Ok(Some(bytes))
    }

    pub(super) fn write(&self, record: Record, payload: &[u8]) -> Result<()> {
        if self.access != Access::Write || payload.len() > MAX_STORED_BYTES {
            bail!("credential write requires exclusive access within the storage limit");
        }
        crate::fs_private::write_anchored_parts_atomic(&self.dir, record.name(), &[payload], true)
            .context("publishing credentials")?;
        self.flush()
    }

    pub(super) fn remove_vault(&self) -> Result<()> {
        if self.access != Access::Write {
            bail!("credential removal requires exclusive access");
        }
        self.unlink(&CString::new(VAULT_FILE_NAME)?)?;
        self.flush()
    }

    fn flush(&self) -> Result<()> {
        #[cfg(test)]
        if self.fail_flush.replace(false) {
            bail!("credentials were changed, but the change could not be flushed to disk");
        }
        self.dir.sync_all().map_err(|err| {
            anyhow::anyhow!(
                "credentials were changed, but the change could not be flushed to disk: {err}"
            )
        })
    }

    fn unlink(&self, name: &CStr) -> io::Result<()> {
        // SAFETY: the verified directory FD and single-component name are live.
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn cleanup_temps(&self) {
        let Ok(handle) = open_at(&self.dir, c".", DIRECTORY_FLAGS, 0) else {
            return;
        };
        // SAFETY: successful fdopendir takes ownership of this fresh FD.
        let stream = unsafe { libc::fdopendir(handle.as_raw_fd()) };
        if stream.is_null() {
            return;
        }
        let _ = handle.into_raw_fd();
        let mut removed = false;
        loop {
            // SAFETY: stream is live and only this thread advances it.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            // SAFETY: d_name is NUL-terminated and borrowed until the next call.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if !name.to_str().is_ok_and(is_atomic_temp) {
                continue;
            }
            let Ok(file) = open_at(&self.dir, name, libc::O_RDONLY | PRIVATE_FILE_FLAGS, 0) else {
                continue;
            };
            if file
                .metadata()
                .is_ok_and(|meta| is_private_regular_file(&meta))
            {
                removed |= self.unlink(name).is_ok();
            }
        }
        // SAFETY: this function owns the stream and closes it exactly once.
        unsafe { libc::closedir(stream) };
        if removed {
            let _ = self.dir.sync_all();
        }
    }
}

fn is_atomic_temp(name: &str) -> bool {
    let name = name.strip_prefix('.').unwrap_or(name);
    let Some((target, suffix)) = name.split_once(".tmp.") else {
        return false;
    };
    if !matches!(target, CREDENTIALS_FILE_NAME | VAULT_FILE_NAME) {
        return false;
    }
    let Some((pid, seq)) = suffix.split_once('.') else {
        return false;
    };
    pid.bytes().all(|c| c.is_ascii_digit())
        && seq.bytes().all(|c| c.is_ascii_digit())
        && pid.parse::<u32>().is_ok()
        && seq.parse::<u64>().is_ok()
}
