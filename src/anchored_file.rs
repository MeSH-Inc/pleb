use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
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

pub(crate) fn open_state_directory(path: &Path) -> io::Result<File> {
    open_state_directory_with_parent(path, false).map(|(_, directory, _)| directory)
}

/// Sync the parent only when this call created the leaf or repaired its mode.
pub(crate) fn ensure_private_directory_fd(path: &Path) -> io::Result<File> {
    ensure_private_directory(path, false)
}

/// Always sync the parent, for stores whose contract orders directory syncs.
pub(crate) fn ensure_private_directory_fd_synced(path: &Path) -> io::Result<File> {
    ensure_private_directory(path, true)
}

fn ensure_private_directory(path: &Path, always_sync: bool) -> io::Result<File> {
    let (parent, directory, created) = open_state_directory_with_parent(path, true)?;
    let mut sync_parent = always_sync || created;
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
        directory.sync_all()?;
        sync_parent = true;
    }
    if sync_parent {
        parent.sync_all()?;
    }
    Ok(directory)
}

fn open_state_directory_with_parent(path: &Path, create: bool) -> io::Result<(File, File, bool)> {
    // Normalize trailing separators and dots before applying O_NOFOLLOW to the leaf.
    let normalized: std::path::PathBuf = path.components().collect();
    let mut components = normalized.components().peekable();
    if components.peek().is_none() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let mut parent = open_directory(if normalized.is_absolute() {
        components.next();
        Path::new("/")
    } else {
        Path::new(".")
    })?;
    while let Some(component) = components.next() {
        let name = CString::new(component.as_os_str().as_bytes())?;
        if components.peek().is_none() {
            let (directory, created) =
                open_state_component(&parent, &name, DIRECTORY_FLAGS, create, 0o700)?;
            return Ok((parent, directory, created));
        }
        // Keep ancestor aliases such as macOS /tmp and /var traversable.
        let (directory, created) = open_state_component(
            &parent,
            &name,
            DIRECTORY_FLAGS & !libc::O_NOFOLLOW,
            create && matches!(component, Component::Normal(_)),
            0o755,
        )?;
        if created {
            parent.sync_all()?;
        }
        parent = directory;
    }
    let directory = open_at(&parent, c".", DIRECTORY_FLAGS, 0)?;
    Ok((parent, directory, false))
}

// A concurrent creator can win between openat and mkdirat. The caller
// still syncs the parent after opening the directory in that case.
fn open_state_component(
    parent: &File,
    name: &CStr,
    flags: libc::c_int,
    create: bool,
    mode: libc::mode_t,
) -> io::Result<(File, bool)> {
    match open_at(parent, name, flags, 0) {
        Ok(directory) => return Ok((directory, false)),
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // SAFETY: parent owns the directory FD and name is a live C string.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    open_at(parent, name, flags | libc::O_NOFOLLOW, 0).map(|directory| (directory, true))
}

pub(crate) fn open_at(
    directory: &impl AsFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    // SAFETY: the directory FD is borrowed and the name is a live C string.
    let open = |flags| unsafe {
        libc::openat(
            directory.as_fd().as_raw_fd(),
            name.as_ptr(),
            flags,
            libc::c_uint::from(mode),
        )
    };
    let mut fd = open(flags);
    if fd < 0 {
        let error = io::Error::last_os_error();
        // Concurrent first openat(O_CREAT | O_NOFOLLOW) on macOS can
        // return ENOENT to the losers after one caller created the inode.
        // Join that inode once, without creating a replacement or
        // weakening O_NOFOLLOW. Exclusive and ordinary reads never retry.
        if flags & (libc::O_CREAT | libc::O_EXCL) != libc::O_CREAT
            || error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        fd = open(flags & !libc::O_CREAT);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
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

pub(crate) fn read_at_most(file: &File, expected_len: u64, limit: u64) -> io::Result<Vec<u8>> {
    // Sizing the buffer up front avoids growing it by doubling. A long-lived process would
    // otherwise keep the discarded blocks in its allocator.
    let expected = expected_len.min(limit);
    let mut bytes = Vec::with_capacity(usize::try_from(expected).unwrap_or(0));
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_creators_join_one_private_lock_inode() {
        let state = crate::test_state::TempStateDir::new();
        let dir = open_state_directory(state.path()).unwrap();
        let flags = libc::O_CREAT | libc::O_RDWR | PRIVATE_FILE_FLAGS;
        let barrier = std::sync::Barrier::new(8);
        let results = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..32)
                            .map(|index| {
                                let name = CString::new(format!("lock-{index}")).unwrap();
                                barrier.wait();
                                open_at(&dir, &name, flags, 0o600)
                                    .and_then(|file| file.metadata())
                                    .map(|meta| (meta.dev(), meta.ino()))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .collect::<Vec<_>>()
        });
        for index in 0..32 {
            let name = CString::new(format!("lock-{index}")).unwrap();
            let actual = open_at(&dir, &name, libc::O_RDONLY | PRIVATE_FILE_FLAGS, 0)
                .unwrap()
                .metadata()
                .unwrap();
            for writer in &results {
                assert_eq!(
                    *writer[index].as_ref().unwrap(),
                    (actual.dev(), actual.ino())
                );
            }
            assert_eq!(
                open_at(&dir, &name, flags | libc::O_EXCL, 0o600)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
        }
    }

    #[test]
    fn a_file_is_read_into_one_buffer_of_its_own_size() {
        let path = std::env::temp_dir().join(format!("pleb-read-{}", std::process::id()));
        std::fs::write(&path, vec![7; 300_000]).unwrap();
        let file = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let expected_len = file.metadata().unwrap().len();
        let bytes = read_at_most(&file, expected_len, u64::MAX).unwrap();
        assert_eq!((bytes.len(), bytes.capacity()), (300_000, 300_000));
    }

    #[test]
    fn only_a_missing_leaf_counts_as_created() {
        let root = std::env::temp_dir().join(format!("pleb-anchored-{}", std::process::id()));
        let leaf = root.join("state");
        let created = |path: &Path| open_state_directory_with_parent(path, true).unwrap().2;
        assert!(created(&leaf));
        assert!(!created(&leaf));
        assert!(!created(&leaf.join(".")));
        std::fs::remove_dir_all(root).unwrap();
    }
}
