use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

pub(crate) const DIRECTORY_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
pub(crate) const PRIVATE_FILE_FLAGS: libc::c_int =
    libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY_FLAGS)
        .open(path)
}

pub(crate) fn ensure_private_directory_fd(path: &Path) -> io::Result<File> {
    // Normalize away trailing separators so they cannot bypass O_NOFOLLOW.
    let leaf_path: std::path::PathBuf = path.components().collect();
    if leaf_path.as_os_str().is_empty() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let (parent_path, leaf) = match leaf_path.parent() {
        Some(parent) => (
            if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            },
            leaf_path
                .components()
                .next_back()
                .expect("nonempty path")
                .as_os_str(),
        ),
        None => (leaf_path.as_path(), OsStr::new(".")),
    };
    fs::create_dir_all(parent_path)?;
    let parent = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent_path)?;
    match DirBuilder::new().mode(0o700).create(&leaf_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let directory = open_at(&parent, &CString::new(leaf.as_bytes())?, DIRECTORY_FLAGS, 0)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    if !owned_by_current_user(&metadata) {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    if metadata.mode() & 0o7777 != 0o700 {
        // SAFETY: this descriptor refers to the verified, user-owned directory.
        if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    parent.sync_all()?;
    Ok(directory)
}

pub(crate) fn open_at(
    directory: &impl AsFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    // SAFETY: the directory FD is borrowed and the name is a live C string.
    let fd = unsafe {
        libc::openat(
            directory.as_fd().as_raw_fd(),
            name.as_ptr(),
            flags,
            libc::c_uint::from(mode),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat produces a newly owned FD.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn open_path_without_symlinks(path: &Path) -> io::Result<File> {
    // Component parsing and alias normalization discard directory suffixes.
    let original = path.as_os_str().as_bytes();
    if original.ends_with(b"/") || original.ends_with(b"/.") {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    #[cfg(target_os = "macos")]
    let normalized = normalize_macos_system_root_alias(path);
    #[cfg(target_os = "macos")]
    let path = normalized.as_deref().unwrap_or(path);
    let mut components = path.components().peekable();
    let mut directory = open_directory(if path.is_absolute() {
        components.next();
        Path::new("/")
    } else {
        Path::new(".")
    })?;
    while let Some(component) = components.next() {
        let name: &OsStr = component.as_os_str();
        let name = CString::new(name.as_bytes())?;
        if components.peek().is_none() && matches!(component, Component::Normal(_)) {
            return open_at(&directory, &name, libc::O_RDONLY | PRIVATE_FILE_FLAGS, 0);
        }
        directory = open_at(&directory, &name, DIRECTORY_FLAGS, 0)?;
    }
    Err(io::Error::from_raw_os_error(libc::EISDIR))
}

#[cfg(target_os = "macos")]
fn normalize_macos_system_root_alias(path: &Path) -> Option<std::path::PathBuf> {
    // macOS defines /tmp and /var (including $TMPDIR under /var/folders) as
    // OS root symlinks into /private. Rewriting only those two root prefixes
    // keeps ordinary temp-file imports working while rejecting every user symlink.
    for alias in ["tmp", "var"] {
        if let Ok(rest) = path.strip_prefix(format!("/{alias}")) {
            if !rest.as_os_str().is_empty() {
                return Some(Path::new("/private").join(alias).join(rest));
            }
        }
    }
    None
}

pub(crate) fn owned_by_current_user(metadata: &Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    metadata.uid() == unsafe { libc::geteuid() }
}

pub(crate) fn is_private_regular_file(metadata: &Metadata) -> bool {
    metadata.is_file()
        && metadata.nlink() == 1
        && owned_by_current_user(metadata)
        && metadata.mode() & 0o077 == 0
}

pub(crate) fn read_at_most(file: &File, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}
