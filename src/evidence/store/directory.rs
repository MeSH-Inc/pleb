use std::ffi::{CStr, CString};
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::{integrity, EvidenceError};

use crate::anchored_file::{self, DIRECTORY_FLAGS, PRIVATE_FILE_FLAGS as FILE_FLAGS};
use crate::fs_private::HeldLock;

pub(super) struct Directory(File);

impl Directory {
    pub(super) fn open_state(path: &Path) -> Result<Self, EvidenceError> {
        let file = anchored_file::open_state_directory(path)
            .map_err(|error| opening_error(&path.display().to_string(), error))?;
        Self::verify(file, &path.display().to_string())
    }

    pub(super) fn open_or_create_state(path: &Path) -> Result<Self, EvidenceError> {
        let name = path.display().to_string();
        let file = anchored_file::ensure_private_directory_fd_synced(path)
            .map_err(|error| opening_error(&name, error))?;
        Self::verify(file, &name)
    }

    /// Export into a fresh private directory. Its parent can be a normal
    /// user-selected directory, but never part of the active archive.
    pub(super) fn create_export(state_dir: &Path, to: &Path) -> Result<Self, EvidenceError> {
        let invalid = || {
            EvidenceError::InvalidInput("choose a new directory outside the evidence store".into())
        };
        let leaf = to
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.contains('\0'))
            .ok_or_else(invalid)?;
        let parent = to
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        if parent.starts_with(state_dir.join("evidence").canonicalize()?) {
            return Err(invalid());
        }
        let parent = Self(anchored_file::open_state_directory(&parent)?);
        if parent.exists(leaf)? {
            return Err(invalid());
        }
        parent.create(leaf)
    }

    fn verify(file: File, name: &str) -> Result<Self, EvidenceError> {
        let metadata = file.metadata()?;
        // Unix directories have link counts determined by the filesystem and
        // child directories. The single-link invariant applies to regular files.
        if !metadata.is_dir() || !private_mode(&metadata, 0o700) || metadata.nlink() == 0 {
            return Err(integrity(name));
        }
        Ok(Self(file))
    }

    pub(super) fn open_optional(&self, name: &str) -> Result<Option<Self>, EvidenceError> {
        match self.open_at(name, DIRECTORY_FLAGS, 0) {
            Ok(file) => Self::verify(file, name).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(opening_error(name, error)),
        }
    }

    pub(super) fn open_required(&self, name: &str) -> Result<Self, EvidenceError> {
        self.open_optional(name)?.ok_or_else(|| integrity(name))
    }

    pub(super) fn create(&self, name: &str) -> Result<Self, EvidenceError> {
        self.mkdir(name)?;
        let child = self.open_required(name)?;
        self.sync()?;
        Ok(child)
    }

    pub(super) fn open_or_create(&self, name: &str) -> Result<Self, EvidenceError> {
        let directory = if let Some(directory) = self.open_optional(name)? {
            directory
        } else {
            match self.mkdir(name) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            self.open_required(name)?
        };
        self.sync()?;
        Ok(directory)
    }

    fn mkdir(&self, name: &str) -> io::Result<()> {
        let name = component(name);
        // SAFETY: name is a NUL-terminated single component and the FD is live.
        check(unsafe { libc::mkdirat(self.fd(), name.as_ptr(), 0o700) })
    }

    pub(super) fn lock(&self, name: &str, exclusive: bool) -> Result<HeldLock, EvidenceError> {
        self.lock_optional(name, exclusive)?
            .ok_or_else(|| integrity(name))
    }

    pub(super) fn lock_optional(
        &self,
        name: &str,
        exclusive: bool,
    ) -> Result<Option<HeldLock>, EvidenceError> {
        self.acquire_lock(name, exclusive, false)
    }

    pub(super) fn create_lock(&self, name: &str) -> Result<HeldLock, EvidenceError> {
        self.acquire_lock(name, true, true)?
            .ok_or_else(|| integrity(name))
    }

    fn acquire_lock(
        &self,
        name: &str,
        exclusive: bool,
        create: bool,
    ) -> Result<Option<HeldLock>, EvidenceError> {
        let flags = if exclusive {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        let flags = flags | FILE_FLAGS | if create { libc::O_CREAT } else { 0 };
        let file = match self.open_at(name, flags, 0o600) {
            Ok(file) => file,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(opening_error(name, error)),
        };
        verify_file(&file, name, 0)?;
        let operation = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        loop {
            // SAFETY: file owns the FD for the lifetime of the flock.
            match check(unsafe { libc::flock(file.as_raw_fd(), operation) }) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            }
            let held = HeldLock(file);
            verify_file(&held.0, name, 0)?;
            if create {
                self.sync()?;
            }
            return Ok(Some(held));
        }
    }

    pub(super) fn exists(&self, name: &str) -> Result<bool, EvidenceError> {
        let name = component(name);
        let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstatat receives valid pointers and does not follow the named entry.
        match check(unsafe {
            libc::fstatat(
                self.fd(),
                name.as_ptr(),
                status.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        }) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn read_optional(
        &self,
        name: &str,
        maximum: u64,
    ) -> Result<Option<Vec<u8>>, EvidenceError> {
        self.read_optional_with_minimum(name, 0, maximum)
    }

    fn read_optional_with_minimum(
        &self,
        name: &str,
        minimum: u64,
        maximum: u64,
    ) -> Result<Option<Vec<u8>>, EvidenceError> {
        let Some(file) = self.open_file_optional(name)? else {
            return Ok(None);
        };
        let size = verify_file(&file, name, maximum)?;
        if size < minimum {
            return Err(integrity(name));
        }
        let bytes = anchored_file::read_at_most(&file, size, size + 1)?;
        if bytes.len() as u64 != size || verify_file(&file, name, maximum)? != size {
            return Err(integrity(name));
        }
        Ok(Some(bytes))
    }

    pub(super) fn read_required(&self, name: &str, maximum: u64) -> Result<Vec<u8>, EvidenceError> {
        self.read_optional(name, maximum)?
            .ok_or_else(|| integrity(name))
    }

    pub(super) fn read_exact(&self, name: &str, size: u64) -> Result<Vec<u8>, EvidenceError> {
        self.read_optional_with_minimum(name, size, size)?
            .ok_or_else(|| integrity(name))
    }

    pub(super) fn file_size(&self, name: &str, maximum: u64) -> Result<u64, EvidenceError> {
        let file = self
            .open_file_optional(name)?
            .ok_or_else(|| integrity(name))?;
        verify_file(&file, name, maximum)
    }

    pub(super) fn inspect_required<T>(
        &self,
        name: &str,
        maximum: u64,
        inspect: impl FnOnce(&File, u64) -> Result<T, EvidenceError>,
    ) -> Result<T, EvidenceError> {
        let file = self
            .open_file_optional(name)?
            .ok_or_else(|| integrity(name))?;
        let size = verify_file(&file, name, maximum)?;
        let result = inspect(&file, size);
        if verify_file(&file, name, size)? != size {
            return Err(integrity(name));
        }
        result
    }

    pub(super) fn verify_sha256_exact(
        &self,
        name: &str,
        size: u64,
        expected_sha256: &str,
    ) -> Result<(), EvidenceError> {
        let (bytes, sha256) = self.hash_file(name, size)?;
        if bytes != size || sha256 != expected_sha256 {
            return Err(integrity(name));
        }
        Ok(())
    }

    pub(super) fn hash_file(&self, name: &str, limit: u64) -> Result<(u64, String), EvidenceError> {
        let file = self
            .open_file_optional(name)?
            .ok_or_else(|| integrity(name))?;
        let size = verify_file(&file, name, limit)?;
        let read_limit = size.saturating_add(1);
        let mut reader = (&file).take(read_limit);
        let mut buffer = [0; 64 * 1024];
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => digest.update(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if read_limit - reader.limit() != size || verify_file(&file, name, size)? != size {
            return Err(integrity(name));
        }
        Ok((size, crate::fetch::sha256_digest_hex(digest.finish())))
    }

    pub(super) fn copy_verified(
        &self,
        name: &str,
        size: u64,
        digest: &str,
        to: &Self,
    ) -> Result<(), EvidenceError> {
        let file = self
            .open_file_optional(name)?
            .ok_or_else(|| integrity(name))?;
        if verify_file(&file, name, size)? != size {
            return Err(integrity(name));
        }
        let mut target = to.new_file(name)?;
        if io::copy(&mut (&file).take(size + 1), &mut target)? != size {
            return Err(integrity(name));
        }
        target.sync_all()?;
        to.verify_sha256_exact(name, size, digest)
    }

    fn open_file_optional(&self, name: &str) -> Result<Option<File>, EvidenceError> {
        match self.open_at(name, libc::O_RDONLY | FILE_FLAGS, 0) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(opening_error(name, error)),
        }
    }

    fn new_file(&self, name: &str) -> Result<File, EvidenceError> {
        let file = self
            .open_at(
                name,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | FILE_FLAGS,
                0o600,
            )
            .map_err(|error| opening_error(name, error))?;
        verify_file(&file, name, 0)?;
        Ok(file)
    }

    pub(super) fn create_file(&self, name: &str, bytes: &[u8]) -> Result<(), EvidenceError> {
        let mut file = self.new_file(name)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    }

    pub(super) fn publish(&self, name: &str, bytes: &[u8]) -> Result<(), EvidenceError> {
        let temporary = temporary_name()?;
        self.create_file(&temporary, bytes)?;
        let source = component(&temporary);
        let target = component(name);
        // SAFETY: both names are valid single components under the verified directory.
        // linkat publishes without overwriting, even if the destination is a symlink.
        check(unsafe { libc::linkat(self.fd(), source.as_ptr(), self.fd(), target.as_ptr(), 0) })?;
        self.unlink(&temporary)
    }

    pub(super) fn replace(&self, name: &str, bytes: &[u8]) -> Result<(), EvidenceError> {
        // Replacements are serialized by the destination's external lock.
        let temporary = format!(".tmp-{name}");
        self.unlink_if_present(&temporary)?;
        self.create_file(&temporary, bytes)?;
        self.rename(&temporary, name)
    }

    pub(super) fn rename(&self, source: &str, target: &str) -> Result<(), EvidenceError> {
        let source = component(source);
        let target = component(target);
        // SAFETY: both names are valid single components under the verified directory.
        check(unsafe { libc::renameat(self.fd(), source.as_ptr(), self.fd(), target.as_ptr()) })?;
        self.sync()
    }

    pub(super) fn unlink(&self, name: &str) -> Result<(), EvidenceError> {
        self.unlink_at(name, 0).map_err(Into::into)
    }

    pub(super) fn unlink_if_present(&self, name: &str) -> Result<(), EvidenceError> {
        match self.unlink_at(name, 0) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(Into::into),
        }
    }

    pub(super) fn remove_directory(&self, name: &str) -> Result<(), EvidenceError> {
        self.unlink_at(name, libc::AT_REMOVEDIR).map_err(Into::into)
    }

    fn unlink_at(&self, name: &str, flags: libc::c_int) -> io::Result<()> {
        let name = component(name);
        // SAFETY: name is a NUL-terminated single component and the FD is live.
        check(unsafe { libc::unlinkat(self.fd(), name.as_ptr(), flags) })
    }

    pub(super) fn remove_matching(
        &self,
        predicate: impl Fn(&str) -> bool,
    ) -> Result<(), EvidenceError> {
        let mut removed = false;
        for name in self.names()?.into_iter().filter(|name| predicate(name)) {
            self.unlink(&name)?;
            removed = true;
        }
        if removed {
            self.sync()?;
        }
        Ok(())
    }

    pub(super) fn try_for_each_name(
        &self,
        mut visit: impl FnMut(&str) -> Result<(), EvidenceError>,
    ) -> Result<(), EvidenceError> {
        // A separate open file description keeps readdir's position local to this scan.
        let handle = self.open_at(".", DIRECTORY_FLAGS, 0)?;
        // SAFETY: successful fdopendir takes ownership of this live directory FD.
        let stream = unsafe { libc::fdopendir(handle.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let _ = handle.into_raw_fd();
        let stream = DirectoryStream(stream);
        loop {
            // SAFETY: errno is thread-local and readdir's entry is valid until the next call.
            let entry = unsafe {
                *errno() = 0;
                libc::readdir(stream.0)
            };
            if entry.is_null() {
                // SAFETY: this is the same thread-local errno accessed above.
                let error = unsafe { *errno() };
                if error != 0 {
                    return Err(io::Error::from_raw_os_error(error).into());
                }
                break;
            }
            // SAFETY: d_name is a NUL-terminated field in the live directory entry.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let name = name
                .to_str()
                .map_err(|_| integrity("non-UTF-8 directory entry"))?;
            if !matches!(name, "." | "..") {
                visit(name)?;
            }
        }
        Ok(())
    }

    pub(super) fn names(&self) -> Result<Vec<String>, EvidenceError> {
        let mut entries = Vec::new();
        self.try_for_each_name(|name| {
            entries.push(name.to_owned());
            Ok(())
        })?;
        entries.sort_unstable();
        Ok(entries)
    }

    pub(super) fn sync(&self) -> Result<(), EvidenceError> {
        self.0.sync_all().map_err(Into::into)
    }

    fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    fn open_at(&self, name: &str, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
        anchored_file::open_at(&self.0, &component(name), flags, mode)
    }
}

struct DirectoryStream(*mut libc::DIR);

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this stream owns the fdopendir handle.
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(any(target_os = "netbsd", target_os = "openbsd", target_os = "android"))]
use libc::__errno as errno;
#[cfg(any(target_os = "linux", target_os = "dragonfly"))]
use libc::__errno_location as errno;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
use libc::__error as errno;

fn verify_file(file: &File, name: &str, maximum: u64) -> Result<u64, EvidenceError> {
    let metadata = file.metadata()?;
    if !anchored_file::is_private_regular_file(&metadata)
        || metadata.mode() & 0o7777 != 0o600
        || metadata.len() > maximum
    {
        return Err(integrity(name));
    }
    Ok(metadata.len())
}

fn private_mode(metadata: &Metadata, mode: u32) -> bool {
    anchored_file::owned_by_current_user(metadata) && metadata.mode() & 0o7777 == mode
}

fn component(name: &str) -> CString {
    assert!(!name.is_empty() && !name.contains('/') && name != "..");
    CString::new(name).expect("filesystem component has no NUL")
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn opening_error(name: &str, error: io::Error) -> EvidenceError {
    if matches!(
        error.raw_os_error(),
        Some(libc::ELOOP | libc::ENOTDIR | libc::EACCES | libc::EPERM)
    ) {
        integrity(name)
    } else {
        error.into()
    }
}

fn temporary_name() -> Result<String, EvidenceError> {
    let random = ring::rand::generate::<[u8; 16]>(&ring::rand::SystemRandom::new())
        .map_err(|_| io::Error::other("failed to generate evidence temporary filename"))?
        .expose();
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(".tmp-{suffix}"))
}
