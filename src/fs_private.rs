//! Pure private-directory, file-locking, atomic-write, and cache-dir-tag primitives.
//!
//! Foundation module depending only on `std`, `anyhow`, `libc`, and `crate::anchored_file`.
//! Lower layers (`policy`, `auth`, `stats`, `search`) import these helpers directly instead
//! of coupling upward to `crate::context::RuntimeContext`.

use anyhow::Result;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

mod directory;
pub(crate) use directory::AnchoredDir;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A missing counter is generation zero. A present counter must be one
/// positive base-ten u64, optionally followed by a newline. Never turn
/// corrupt or unreadable state into permission to publish an older write.
pub(crate) fn read_generation_file(path: &Path) -> Result<u64> {
    use std::io::Read;
    let Some(file) = open_private_read_optional(path)? else {
        return Ok(0);
    };
    let mut raw = String::new();
    file.take(22).read_to_string(&mut raw)?;
    let digits = raw.strip_suffix('\n').unwrap_or(&raw);
    if raw.len() > 21 || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("invalid cache generation");
    }
    Ok(digits.parse()?)
}

pub(crate) fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

pub(crate) fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Formats human-readable bytes (`B`, `KiB`, `MiB`, `GiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn scan_jsonl_lines<E: From<std::io::Error>, F>(
    file: std::fs::File,
    mut f: F,
) -> std::result::Result<(), E>
where
    F: FnMut(&[u8]) -> std::result::Result<bool, E>,
{
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if !f(line)? {
            break;
        }
    }
    Ok(())
}

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    crate::anchored_file::ensure_private_directory_fd(path).map_err(|error| {
        anyhow::anyhow!(
            "cannot use {} as a private directory (requires current ownership and no leaf symlink): {error}{}",
            path.display(),
            unwritable_state_hint(&error)
        )
    })?;
    Ok(())
}

/// Flush a private directory's entries, so a rename or removal inside it survives power loss.
pub(crate) fn sync_private_dir(path: &Path) -> std::io::Result<()> {
    crate::anchored_file::open_state_directory(path)?.sync_all()
}

/// Explains a permission refusal on pleb state, which inside an agent sandbox means the CLI
/// cannot reach `~/.pleb` or the Keychain at all.
fn unwritable_state_hint(error: &std::io::Error) -> &'static str {
    if matches!(
        error.raw_os_error(),
        Some(libc::EPERM | libc::EACCES | libc::EROFS)
    ) {
        return "; this process cannot write pleb state (inside an agent sandbox, use the pleb MCP tools, \
                or set PLEB_HOME to a writable directory and pass credentials with PLEB_CREDENTIALS)";
    }
    ""
}

/// Resolve a path once. Lock, append and rename operations must not reopen
/// its parent by name in the middle of a write or a failure cleanup.
fn parent_and_name(path: &Path) -> std::io::Result<(std::fs::File, &std::ffi::OsStr)> {
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "expected a file name")
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg(target_os = "macos")]
    let parent = match parent.to_str() {
        Some("/tmp") => Path::new("/private/tmp"),
        Some("/var") => Path::new("/private/var"),
        _ => parent,
    };
    Ok((crate::anchored_file::open_state_directory(parent)?, name))
}

fn open_private_file(
    path: &Path,
    flags: libc::c_int,
    label: &str,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    };
    let (parent, name) = parent_and_name(path)?;
    let file = crate::anchored_file::open_at(
        &parent,
        &std::ffi::CString::new(name.as_bytes())?,
        flags | crate::anchored_file::PRIVATE_FILE_FLAGS,
        0o600,
    )?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || !crate::anchored_file::owned_by_current_user(&meta)
        || meta.nlink() > 1
        || (flags & libc::O_CREAT != 0 && meta.nlink() == 0)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to use {label} {}", path.display()),
        ));
    }
    if flags & libc::O_CREAT != 0 && meta.mode() & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

pub(crate) fn open_private_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    open_private_file(path, libc::O_CREAT | libc::O_RDWR, "lock file").map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "cannot open lock file {}: {error}{}",
                path.display(),
                unwritable_state_hint(&error)
            ),
        )
    })
}

pub(crate) fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    open_private_file(
        path,
        libc::O_CREAT | libc::O_APPEND | libc::O_WRONLY,
        "private append file",
    )
}

pub(crate) fn open_private_read_optional(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    match open_private_file(path, libc::O_RDONLY, "private file") {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Private stores using hidden temporary files retain the existing spelling
/// so their own interrupted-write sweepers can still identify them.
pub(crate) fn write_anchored_parts_atomic(
    dir_fd: &std::fs::File,
    name: &str,
    parts: &[&[u8]],
    sync: bool,
) -> std::io::Result<()> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "expected one directory entry",
        ));
    }
    let flush = if sync { Flush::Full } else { Flush::None };
    publish_parts(dir_fd, name.as_ref(), &format!(".{name}"), parts, flush)
}

fn publish_parts(
    directory: &std::fs::File,
    name: &std::ffi::OsStr,
    temporary_base: &str,
    parts: &[&[u8]],
    flush: Flush,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let target = CString::new(name.as_bytes())?;
    let fd = directory.as_raw_fd();
    for _ in 0..16 {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temporary = CString::new(format!("{temporary_base}.tmp.{}.{seq}", std::process::id()))?;
        let mut file = match crate::anchored_file::open_at(
            directory,
            &temporary,
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_EXCL
                | crate::anchored_file::PRIVATE_FILE_FLAGS,
            0o600,
        ) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let published = (|| -> std::io::Result<()> {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            #[cfg(test)]
            check_write_fault("write")?;
            for part in parts {
                file.write_all(part)?;
            }
            #[cfg(test)]
            check_write_fault("flush")?;
            flush_file(&file, flush)?;
            #[cfg(test)]
            {
                check_write_fault("rename")?;
                crate::work::test_gate::pause(crate::work::test_gate::Point::BeforeRename);
            }
            // SAFETY: temporary and target are NUL-terminated single entries.
            // The open descriptor outlives the rename and any cleanup.
            if unsafe { libc::renameat(fd, temporary.as_ptr(), fd, target.as_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })();
        if let Err(err) = published {
            // SAFETY: only our newly created temporary entry is unlinked.
            unsafe { libc::unlinkat(fd, temporary.as_ptr(), 0) };
            return Err(err);
        }
        if matches!(flush, Flush::Full) {
            #[cfg(test)]
            check_write_fault("directory")?;
            directory.sync_all()?;
        }
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "temporary file allocation limit reached",
    ))
}

/// A lock that ends when this value drops. A process that starts at the same moment holds a copy
/// of every open file until it runs its program, and closing the file alone would leave the lock
/// held until then. Wrap a file as soon as its lock is taken, and never one that is not locked.
#[derive(Debug)]
pub struct HeldLock(pub(crate) std::fs::File);

impl HeldLock {
    /// Returns `None` if the lock is held elsewhere.
    pub(crate) fn try_exclusive(file: std::fs::File) -> std::io::Result<Option<Self>> {
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(err),
        }
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn acquire_private_lock(lock_path: &Path) -> std::io::Result<HeldLock> {
    let lock_file = open_private_lock_file(lock_path)?;
    lock_file.lock()?;
    Ok(HeldLock(lock_file))
}

pub fn acquire_private_lock_shared(lock_path: &Path) -> std::io::Result<HeldLock> {
    let lock_file = open_private_lock_file(lock_path)?;
    lock_file.lock_shared()?;
    Ok(HeldLock(lock_file))
}

pub fn try_acquire_private_lock(lock_path: &Path) -> std::io::Result<Option<HeldLock>> {
    HeldLock::try_exclusive(open_private_lock_file(lock_path)?)
}

/// Publish and sync the directory. An error after publication leaves the
/// outcome uncertain. Callers must re-read before applying a delta again.
pub fn write_private_file_atomic(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    write_private_file_atomic_with(path, payload, Flush::Full)
}

/// Like [`write_private_file_atomic`] without flushing to stable storage. The rename stays
/// atomic, so readers see the old or the new file; a power loss may revert it. For advisory
/// state that is cheap to lose, such as provider cooldowns and counters.
pub fn write_private_file_atomic_advisory(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    write_private_file_atomic_with(path, payload, Flush::None)
}

#[derive(Clone, Copy)]
enum Flush {
    Full,
    None,
}

fn flush_file(file: &std::fs::File, flush: Flush) -> std::io::Result<()> {
    match flush {
        Flush::Full => file.sync_all(),
        Flush::None => Ok(()),
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn fail_next_atomic_write_at(stage: &'static str) {
    FAIL_AT.set(Some(stage));
}

#[cfg(test)]
fn check_write_fault(stage: &str) -> std::io::Result<()> {
    if FAIL_AT.get() == Some(stage) {
        FAIL_AT.set(None);
        return Err(std::io::Error::other(format!("interrupted at {stage}")));
    }
    Ok(())
}

fn write_private_file_atomic_with(
    path: &Path,
    payload: &[u8],
    flush: Flush,
) -> std::io::Result<()> {
    let (directory, name) = parent_and_name(path)?;
    publish_parts(
        &directory,
        name,
        name.to_str().unwrap_or("state.json"),
        &[payload],
        flush,
    )
}

#[cfg(test)]
const CACHE_DIR_TAG_NAME: &str = "CACHEDIR.TAG";
const CACHE_DIR_TAG_CONTENT: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by pleb.\n# For information about cache directory tags see https://bford.info/cachedir/\n";

/// Best-effort creation of a standard `CACHEDIR.TAG` marker inside an already-validated
/// disposable pleb-owned cache directory so cache-aware backup tools skip it automatically.
/// Opens the directory descriptor with `O_NOFOLLOW` and creates the tag via `openat`
/// so neither a symlinked directory nor a symlinked tag entry is ever followed.
pub(crate) fn ensure_cache_dir_tag(dir: &Path) {
    let Ok(dir_fd) = crate::anchored_file::open_state_directory(dir) else {
        return;
    };
    ensure_cache_directory_tag_at(&dir_fd);
}

fn ensure_cache_directory_tag_at(dir_fd: &std::fs::File) {
    let Ok(meta) = dir_fd.metadata() else {
        return;
    };
    if !meta.is_dir() || !crate::anchored_file::owned_by_current_user(&meta) {
        return;
    }
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    if let Ok(mut file) = crate::anchored_file::open_at(dir_fd, c"CACHEDIR.TAG", flags, 0o600) {
        let _ = file.write_all(CACHE_DIR_TAG_CONTENT);
    }
}

/// Reclaims abandoned `{file_name}.tmp.<pid>.<seq>` regular files left by crashed
/// atomic writers in `path.parent()`. Callers must hold the exclusive file lock
/// serializing writes to `path` so no live writer can be creating a matching temp file.
pub(crate) fn cleanup_abandoned_atomic_temps(path: &Path) -> usize {
    let Some(parent) = path.parent() else {
        return 0;
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return 0;
    };
    let prefix = format!("{file_name}.tmp.");
    let Ok(Some(dir)) = AnchoredDir::open_readonly(parent) else {
        return 0;
    };
    let Ok(names) = dir.list_names() else {
        return 0;
    };
    let mut removed = 0usize;
    for name_str in names {
        let Some(rest) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let Some((pid_str, seq_str)) = rest.split_once('.') else {
            continue;
        };
        if pid_str.is_empty()
            || !pid_str.bytes().all(|b| b.is_ascii_digit())
            || seq_str.is_empty()
            || !seq_str.bytes().all(|b| b.is_ascii_digit())
            || pid_str.parse::<u32>().is_err()
            || seq_str.parse::<u64>().is_err()
        {
            continue;
        }
        let Ok(st) = dir.stat_nofollow(&name_str) else {
            continue;
        };
        // SAFETY: geteuid reads the process identity and takes no pointers.
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_uid != unsafe { libc::geteuid() }
            || st.st_nlink != 1
        {
            continue;
        }
        if dir.unlink(&name_str).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Remove a state-directory file or directory without following symlinks.
pub(crate) fn remove_private_state_entry(path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing to clear symlinked state entry {}", path.display());
    }
    if !crate::anchored_file::owned_by_current_user(&meta) {
        anyhow::bail!(
            "refusing to clear state entry not owned by current user: {}",
            path.display()
        );
    }
    if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn held_locks_end_while_a_starting_process_still_has_the_file_open() {
        let dir = crate::test_state::TempStateDir::new();
        let path = dir.path().join("x.lock");
        let try_lock = || try_acquire_private_lock(&path).unwrap();
        let acquire: [&dyn Fn() -> HeldLock; 3] = [
            &|| acquire_private_lock(&path).unwrap(),
            &|| acquire_private_lock_shared(&path).unwrap(),
            &|| try_lock().unwrap(),
        ];
        for acquire in acquire {
            let held = acquire();
            // A descriptor inherited across fork shares the lock, and so does a clone.
            let _inherited = held.0.try_clone().unwrap();
            assert!(try_lock().is_none());
            drop(held);
            assert!(try_lock().is_some());
        }
    }

    #[test]
    fn private_open_rejects_hard_links_before_mode_changes_and_fifos_without_blocking() {
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{symlink, PermissionsExt},
        };
        let state = crate::test_state::TempStateDir::new();
        let source = state.join("unrelated");
        std::fs::write(&source, b"preserved").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
        let alias = state.join("lock");
        std::fs::hard_link(&source, &alias).unwrap();
        assert!(open_private_lock_file(&alias).is_err());
        assert!(open_private_append(&alias).is_err());
        assert!(open_private_read_optional(&alias).is_err());
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"preserved");
        let pipe = state.join("fifo");
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is the NUL-terminated path in the isolated test directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_private_read_optional(&pipe).is_err());
        assert!(open_private_lock_file(&pipe).is_err());
        assert!(open_private_append(&pipe).is_err());
        let child = state.join("child");
        ensure_private_dir(&child).unwrap();
        let wrong = state.join("redirect");
        symlink(&child, &wrong).unwrap();
        assert!(write_private_file_atomic(&wrong.join("state"), b"bad").is_err());
        assert!(open_private_lock_file(&wrong.join("state")).is_err());
        assert!(!child.join("state").exists());
    }

    #[test]
    fn atomic_writers_preserve_native_names_and_fail_before_or_after_publication() {
        use std::os::unix::ffi::OsStrExt;
        let state = crate::test_state::TempStateDir::new();
        // APFS admits Unicode names. Linux also permits arbitrary non-NUL bytes.
        let name: &[u8] = if cfg!(target_os = "macos") {
            "résultat-🦀".as_bytes()
        } else {
            b"result-\xff"
        };
        let path = state.join(std::ffi::OsStr::from_bytes(name));
        for stage in ["write", "flush", "rename", "directory"] {
            write_private_file_atomic(&path, b"old").unwrap();
            fail_next_atomic_write_at(stage);
            assert!(write_private_file_atomic(&path, b"new").is_err());
            assert_eq!(
                std::fs::read(&path).unwrap(),
                if stage == "directory" { b"new" } else { b"old" }
            );
            assert_eq!(
                std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
                1
            );
        }
    }

    #[test]
    fn every_atomic_writer_replaces_the_file_and_keeps_it_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-flush", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let path = dir.join("state.json");
        for write in [
            write_private_file_atomic,
            write_private_file_atomic_advisory,
        ] {
            std::fs::write(&path, b"longer old content").unwrap();
            write(&path, b"new").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_abandoned_atomic_temps_removes_only_matching_regular_files() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-ctx-tmp", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();

        let target = dir.join("site-cache.json");
        std::fs::write(&target, b"{}").unwrap();
        let stale_a = dir.join("site-cache.json.tmp.5093.0");
        let stale_b = dir.join("site-cache.json.tmp.99999.42");
        let keep_bak = dir.join("site-cache.json.bak");
        let keep_bad_pid = dir.join("site-cache.json.tmp.notapid.0");
        let keep_plus_pid = dir.join("site-cache.json.tmp.+5093.0");
        let keep_extra_suffix = dir.join("site-cache.json.tmp.5093.0.keep");
        let keep_other = dir.join("other.json.tmp.5093.0");
        for p in [
            &stale_a,
            &stale_b,
            &keep_bak,
            &keep_bad_pid,
            &keep_plus_pid,
            &keep_extra_suffix,
            &keep_other,
        ] {
            std::fs::write(p, b"data").unwrap();
        }
        let keep_dir = dir.join("site-cache.json.tmp.777.0");
        std::fs::create_dir(&keep_dir).unwrap();

        let (sym_target, sym_link) = {
            let sym_target = dir.join("protected.txt");
            let sym_link = dir.join("site-cache.json.tmp.888.1");
            std::fs::write(&sym_target, b"keep-me").unwrap();
            std::os::unix::fs::symlink(&sym_target, &sym_link).unwrap();
            (sym_target, sym_link)
        };

        let removed = cleanup_abandoned_atomic_temps(&target);
        assert_eq!(removed, 2);
        assert!(!stale_a.exists());
        assert!(!stale_b.exists());
        assert!(target.exists());
        assert!(keep_bak.exists());
        assert!(keep_bad_pid.exists());
        assert!(keep_plus_pid.exists());
        assert!(keep_extra_suffix.exists());
        assert!(keep_other.exists());
        assert!(keep_dir.is_dir());
        assert!(std::fs::symlink_metadata(&sym_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&sym_target).unwrap(), b"keep-me");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_cache_dir_tag_writes_standard_signature_and_refuses_symlinks() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-ctx-tag", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();

        ensure_cache_dir_tag(&dir);
        let tag = dir.join(CACHE_DIR_TAG_NAME);
        let content = std::fs::read_to_string(&tag).unwrap();
        assert!(content.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"));

        // Idempotent when already present.
        ensure_cache_dir_tag(&dir);
        assert_eq!(std::fs::read_to_string(&tag).unwrap(), content);

        std::fs::remove_file(&tag).unwrap();
        let target = dir.join("protected.txt");
        std::fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, &tag).unwrap();
        ensure_cache_dir_tag(&dir);
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");

        // Symlinked directory itself must never be followed or tagged.
        let real_user_dir = dir.join("user-data");
        ensure_private_dir(&real_user_dir).unwrap();
        let sym_dir = dir.join("symlinked-cache-dir");
        std::os::unix::fs::symlink(&real_user_dir, &sym_dir).unwrap();
        ensure_cache_dir_tag(&sym_dir);
        assert!(!real_user_dir.join(CACHE_DIR_TAG_NAME).exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
