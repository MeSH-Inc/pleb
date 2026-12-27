//! Pure private-directory, file-locking, atomic-write, and cache-dir-tag primitives.
//!
//! Foundation module depending only on `std`, `anyhow`, `libc`, and `crate::anchored_file`.
//! Lower layers (`policy`, `auth`, `stats`, `search`) import these helpers directly instead
//! of coupling upward to `crate::context::RuntimeContext`.

use anyhow::Result;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn open_private_file(
    path: &Path,
    opts: &mut std::fs::OpenOptions,
    label: &str,
    tighten_mode: bool,
    with_hint: bool,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    opts.custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path).map_err(|error| {
        if with_hint {
            std::io::Error::new(
                error.kind(),
                format!(
                    "cannot open {label} {}: {error}{}",
                    path.display(),
                    unwritable_state_hint(&error)
                ),
            )
        } else {
            error
        }
    })?;
    let meta = file.metadata()?;
    let current_uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != current_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to use {label} {}", path.display()),
        ));
    }
    if tighten_mode && meta.mode() & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

pub(crate) fn open_private_lock_file(lock_path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600);
    open_private_file(lock_path, &mut opts, "lock file", true, true)
}

pub(crate) fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    open_private_file(path, &mut opts, "private append file", true, false)
}

pub(crate) fn open_private_read_optional(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    match open_private_file(path, &mut opts, "private file", false, false) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Atomically writes `parts` to `name` inside an already-verified anchored directory descriptor
/// using a dot-prefixed temp file (`.{name}.tmp.<pid>.<seq>`, `0o600`, `O_EXCL | O_NOFOLLOW`).
pub(crate) fn write_anchored_parts_atomic(
    dir_fd: &std::fs::File,
    name: &str,
    parts: &[&[u8]],
    sync: bool,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{name}.tmp.{}.{seq}", std::process::id());
    let c_tmp = CString::new(tmp_name.as_str())?;
    let c_final = CString::new(name)?;
    let mut file = crate::anchored_file::open_at(
        dir_fd,
        &c_tmp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | crate::anchored_file::PRIVATE_FILE_FLAGS,
        0o600,
    )?;
    let write_res = (|| -> std::io::Result<()> {
        for part in parts {
            file.write_all(part)?;
        }
        if sync {
            file.sync_all()?;
        }
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        // SAFETY: `dir_fd` is an open verified directory fd and `c_tmp` is a valid NUL-terminated
        // single-component filename created by this call.
        unsafe {
            let _ = libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(err);
    }
    // SAFETY: `dir_fd` is an open verified directory fd and `c_tmp`/`c_final` are valid
    // NUL-terminated single-component filenames in that directory.
    if unsafe {
        libc::renameat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            dir_fd.as_raw_fd(),
            c_final.as_ptr(),
        )
    } != 0
    {
        let err = std::io::Error::last_os_error();
        // SAFETY: `dir_fd` is an open verified directory fd and `c_tmp` is a valid NUL-terminated
        // single-component filename created by this call.
        unsafe {
            let _ = libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(err);
    }
    if sync {
        dir_fd.sync_all()?;
    }
    Ok(())
}

pub fn acquire_private_lock(lock_path: &Path) -> std::io::Result<std::fs::File> {
    let lock_file = open_private_lock_file(lock_path)?;
    lock_file.lock()?;
    Ok(lock_file)
}

pub fn acquire_private_lock_shared(lock_path: &Path) -> std::io::Result<std::fs::File> {
    let lock_file = open_private_lock_file(lock_path)?;
    lock_file.lock_shared()?;
    Ok(lock_file)
}

pub fn try_acquire_private_lock(lock_path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let lock_file = open_private_lock_file(lock_path)?;
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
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

/// Like [`write_private_file_atomic`], but only orders the content before the rename. A power
/// loss may revert the file and cannot leave it empty or cut off. For files whose last change is
/// cheap to lose and whose older content is not.
pub(crate) fn write_private_file_atomic_ordered(
    path: &Path,
    payload: &[u8],
) -> std::io::Result<()> {
    write_private_file_atomic_with(path, payload, Flush::Ordered)
}

#[derive(Clone, Copy)]
enum Flush {
    Full,
    Ordered,
    None,
}

fn flush_file(file: &std::fs::File, flush: Flush) -> std::io::Result<()> {
    match flush {
        Flush::Full => file.sync_all(),
        #[cfg(target_os = "macos")]
        Flush::Ordered => {
            use std::os::fd::AsRawFd;
            // Some file systems lack the barrier.
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == -1 {
                return file.sync_all();
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        Flush::Ordered => file.sync_data(),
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
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("path has no parent directory: {}", path.display()),
            ));
        }
    };
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let pid = std::process::id();

    let (temp_path, mut temp_file) = (0..16)
        .find_map(|_| {
            let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!("{file_name}.tmp.{pid}.{seq}"));
            let mut opts = std::fs::OpenOptions::new();
            opts.create_new(true).write(true);
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            match opts.open(&candidate) {
                Ok(file) => Some(Ok((candidate, file))),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(err) => Some(Err(err)),
            }
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("failed to allocate temporary file in {}", parent.display()),
            )
        })??;

    let write_result = (|| -> std::io::Result<()> {
        {
            use std::os::unix::fs::PermissionsExt;
            temp_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(test)]
        check_write_fault("write")?;
        temp_file.write_all(payload)?;
        #[cfg(test)]
        check_write_fault("flush")?;
        flush_file(&temp_file, flush)?;
        #[cfg(test)]
        check_write_fault("rename")?;
        Ok(())
    })();
    drop(temp_file);

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }
    if matches!(flush, Flush::Full) {
        #[cfg(test)]
        check_write_fault("directory")?;
        sync_private_dir(parent)?;
    }
    Ok(())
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
    let Ok(meta) = dir_fd.metadata() else {
        return;
    };
    if !meta.is_dir() || !crate::anchored_file::owned_by_current_user(&meta) {
        return;
    }
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    if let Ok(mut file) = crate::anchored_file::open_at(&dir_fd, c"CACHEDIR.TAG", flags, 0o600) {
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
    let dir_fd = {
        let Ok(fd) = crate::anchored_file::open_state_directory(parent) else {
            return 0;
        };
        let Ok(meta) = fd.metadata() else {
            return 0;
        };
        if !meta.is_dir() || !crate::anchored_file::owned_by_current_user(&meta) {
            return 0;
        }
        fd
    };
    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return 0;
    };

    let mut removed = 0usize;
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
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
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        let Ok(c_name) = CString::new(name_str) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            continue;
        }
        let current_uid = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != current_uid {
            continue;
        }
        if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } == 0 {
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
    fn every_atomic_writer_replaces_the_file_and_keeps_it_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-flush", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let path = dir.join("state.json");
        for write in [
            write_private_file_atomic,
            write_private_file_atomic_ordered,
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
