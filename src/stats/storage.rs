//! Read-side storage footprint scanner and re-exports of `crate::usage::storage`.

use serde::Serialize;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::fs_private::{is_zero_u64, is_zero_usize};

#[cfg(test)]
pub(crate) use crate::usage::storage::compact_blocking;
pub use crate::usage::storage::{
    clear_failure_log, reset_stats, resolve_stats_config, set_failure_log_mode, validate_month_arg,
    ResetOutcome, FAILURE_LOG_ENV,
};
pub(crate) use crate::usage::storage::{
    count_stored_failures, format_utc_date, format_utc_month, last_day_of_month, list_month_keys,
    load_days, load_failures, parse_date_key, parse_month_key, stats_dir, utc_day_number,
};

/// Bound recursion depth when walking `<state_dir>` for storage footprint.
const MAX_STORAGE_WALK_DEPTH: usize = 8;

/// Point-in-time disk usage of `<state_dir>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StorageFootprint {
    pub page_cache_entries: usize,
    pub page_cache_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub docs_index_cache_entries: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub docs_index_cache_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub search_cache_entries: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub search_cache_bytes: u64,
    pub evidence_bytes: u64,
    pub artifacts_bytes: u64,
    pub cef_cache_bytes: u64,
    pub data_bytes: u64,
    pub stats_bytes: u64,
    pub stats_months: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub failure_log_entries: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub history_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub history_files: usize,
    pub other_bytes: u64,
    pub total_bytes: u64,
}

fn allocated_file_bytes(meta: &std::fs::Metadata) -> u64 {
    // Clamp logical length to physical 512-byte blocks so sparse Chromium cache files
    // report actual disk usage rather than hundreds of GiB of virtual holes, while keeping
    // exact byte counts for small regular files.
    meta.len().min(meta.blocks().saturating_mul(512))
}

fn dir_size_bounded_portable(root: &Path, depth: usize) -> u64 {
    if depth > MAX_STORAGE_WALK_DEPTH {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_file() {
            if let Ok(meta) = entry.metadata() {
                if !meta.file_type().is_symlink() && meta.is_file() {
                    total = total.saturating_add(allocated_file_bytes(&meta));
                }
            }
        } else if file_type.is_dir() && depth < MAX_STORAGE_WALK_DEPTH {
            total = total.saturating_add(dir_size_bounded_portable(&entry.path(), depth + 1));
        }
    }
    total
}

#[cfg(target_os = "macos")]
fn dir_size_bounded_macos_dir(root: &Path, depth: usize) -> Option<u64> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const MACOS_VREG: u32 = 1;
    const MACOS_VDIR: u32 = 2;

    fn walk_fd(dirfd: &OwnedFd, depth: usize, buf: &mut [u8], allow_fallback: bool) -> Option<u64> {
        let mut attrlist = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_OBJTYPE,
            volattr: 0,
            dirattr: 0,
            fileattr: libc::ATTR_FILE_ALLOCSIZE | libc::ATTR_FILE_DATALENGTH,
            forkattr: 0,
        };
        let mut total = 0u64;
        let mut subdirs: Vec<CString> = Vec::new();
        let mut first_call = true;

        loop {
            let count = unsafe {
                libc::getattrlistbulk(
                    dirfd.as_raw_fd(),
                    (&mut attrlist as *mut libc::attrlist).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            if count < 0 {
                if first_call && allow_fallback {
                    return None;
                }
                break;
            }
            first_call = false;
            if count == 0 {
                break;
            }

            let mut pos = 0usize;
            for _ in 0..count {
                if pos.checked_add(4).is_none_or(|end| end > buf.len()) {
                    break;
                }
                let entry_len = u32::from_ne_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
                let attr_set_size = std::mem::size_of::<libc::attribute_set_t>();
                if entry_len < 4 + attr_set_size
                    || pos.checked_add(entry_len).is_none_or(|end| end > buf.len())
                {
                    break;
                }
                let entry = &buf[pos..pos + entry_len];
                pos += entry_len;

                let mut cur = 4usize;
                let returned: libc::attribute_set_t =
                    unsafe { std::ptr::read_unaligned(entry.as_ptr().add(cur).cast()) };
                cur += attr_set_size;

                let mut name_bytes: Option<&[u8]> = None;
                if returned.commonattr & libc::ATTR_CMN_NAME != 0 {
                    let ref_size = std::mem::size_of::<libc::attrreference_t>();
                    if cur + ref_size > entry.len() {
                        continue;
                    }
                    let name_ref: libc::attrreference_t =
                        unsafe { std::ptr::read_unaligned(entry.as_ptr().add(cur).cast()) };
                    let start = (cur as isize).checked_add(name_ref.attr_dataoffset as isize);
                    let len = name_ref.attr_length as usize;
                    if let Some(start) = start.filter(|&s| s >= 0) {
                        let start = start as usize;
                        if let Some(end) = start.checked_add(len) {
                            if end <= entry.len() {
                                let raw = &entry[start..end];
                                let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                                name_bytes = Some(&raw[..nul_pos]);
                            }
                        }
                    }
                    cur += ref_size;
                }

                let mut objtype = 0u32;
                if returned.commonattr & libc::ATTR_CMN_OBJTYPE != 0 {
                    if cur + 4 > entry.len() {
                        continue;
                    }
                    objtype = u32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
                    cur += 4;
                }

                if objtype == MACOS_VREG {
                    let mut alloc_size: Option<u64> = None;
                    if returned.fileattr & libc::ATTR_FILE_ALLOCSIZE != 0 {
                        if cur + 8 > entry.len() {
                            continue;
                        }
                        let raw = i64::from_ne_bytes(entry[cur..cur + 8].try_into().unwrap());
                        alloc_size = Some(raw.max(0) as u64);
                        cur += 8;
                    }
                    let mut data_len: Option<u64> = None;
                    if returned.fileattr & libc::ATTR_FILE_DATALENGTH != 0 {
                        if cur + 8 > entry.len() {
                            continue;
                        }
                        let raw = i64::from_ne_bytes(entry[cur..cur + 8].try_into().unwrap());
                        data_len = Some(raw.max(0) as u64);
                    }
                    let file_bytes = match (data_len, alloc_size) {
                        (Some(len), Some(alloc)) => len.min(alloc),
                        (Some(len), None) => len,
                        (None, Some(alloc)) => alloc,
                        (None, None) => 0,
                    };
                    total = total.saturating_add(file_bytes);
                } else if objtype == MACOS_VDIR && depth < MAX_STORAGE_WALK_DEPTH {
                    if let Some(name) = name_bytes {
                        if !name.is_empty() && name != b"." && name != b".." {
                            if let Ok(c_name) = CString::new(name) {
                                subdirs.push(c_name);
                            }
                        }
                    }
                }
            }
        }

        for sub in subdirs {
            let sub_fd = unsafe {
                libc::openat(
                    dirfd.as_raw_fd(),
                    sub.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if sub_fd >= 0 {
                let owned = unsafe { OwnedFd::from_raw_fd(sub_fd) };
                if let Some(sub_bytes) = walk_fd(&owned, depth + 1, buf, false) {
                    total = total.saturating_add(sub_bytes);
                }
            }
        }

        Some(total)
    }

    let c_root = CString::new(root.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut buf = vec![0u8; 64 * 1024];
    walk_fd(&owned, depth, &mut buf, true)
}

fn dir_size_bounded(root: &Path, depth: usize) -> u64 {
    if depth > MAX_STORAGE_WALK_DEPTH {
        return 0;
    }
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return allocated_file_bytes(&meta);
    }
    if !meta.is_dir() {
        return 0;
    }
    #[cfg(target_os = "macos")]
    if let Some(bytes) = dir_size_bounded_macos_dir(root, depth) {
        return bytes;
    }
    dir_size_bounded_portable(root, depth)
}

fn cache_dir_footprint(cache_dir: &Path, ext: &str, recurse_subdirs: bool) -> (usize, u64) {
    let Ok(meta) = std::fs::symlink_metadata(cache_dir) else {
        return (0, 0);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return (0, 0);
    }
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut logical_match_bytes = 0u64;
    let mut dir_bytes = 0u64;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_file() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            dir_bytes = dir_bytes.saturating_add(allocated_file_bytes(&meta));
            let file_name = entry.file_name();
            if Path::new(&file_name).extension().and_then(|e| e.to_str()) == Some(ext) {
                count += 1;
                if recurse_subdirs {
                    logical_match_bytes = logical_match_bytes.saturating_add(meta.len());
                }
            }
        } else if recurse_subdirs && file_type.is_dir() {
            dir_bytes = dir_bytes.saturating_add(dir_size_bounded(&entry.path(), 1));
        }
    }
    (count, dir_bytes.max(logical_match_bytes))
}

/// Scans `<state_dir>` without following symlinks to report disk footprint per subsystem.
pub(crate) fn compute_storage_footprint(state_dir: &Path) -> StorageFootprint {
    if !state_dir.exists() {
        return StorageFootprint::default();
    }
    let (page_cache_entries, page_cache_bytes) =
        cache_dir_footprint(&state_dir.join("page-cache"), "plebcache", true);
    let (docs_index_cache_entries, docs_index_cache_bytes) =
        cache_dir_footprint(&state_dir.join("docs-index-cache"), "plebcache", true);
    let (search_cache_entries, search_cache_bytes) =
        cache_dir_footprint(&state_dir.join("search-cache"), "json", false);
    let evidence_bytes = dir_size_bounded(&state_dir.join("evidence"), 0);
    let artifacts_bytes = dir_size_bounded(&state_dir.join("artifacts"), 0);
    let cef_cache_bytes = dir_size_bounded(&state_dir.join("cef-cache"), 0);
    let data_bytes = dir_size_bounded(&state_dir.join("data"), 0);
    let stats_bytes = dir_size_bounded(&stats_dir(state_dir), 0);
    let stats_months = list_month_keys(state_dir).len();
    let failure_log_entries = count_stored_failures(state_dir);
    let history_fp = crate::history::storage_footprint(state_dir);
    let history_bytes = history_fp.bytes;
    let history_files = history_fp.segment_files;

    let mut other_bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some(
                    "page-cache"
                        | "docs-index-cache"
                        | "search-cache"
                        | "evidence"
                        | "artifacts"
                        | "cef-cache"
                        | "data"
                        | "stats"
                        | "history"
                        | "cef"
                )
            ) {
                continue;
            }
            other_bytes = other_bytes.saturating_add(dir_size_bounded(&entry.path(), 0));
        }
    }

    let total_bytes = page_cache_bytes
        .saturating_add(docs_index_cache_bytes)
        .saturating_add(search_cache_bytes)
        .saturating_add(evidence_bytes)
        .saturating_add(artifacts_bytes)
        .saturating_add(cef_cache_bytes)
        .saturating_add(data_bytes)
        .saturating_add(stats_bytes)
        .saturating_add(history_bytes)
        .saturating_add(other_bytes);

    StorageFootprint {
        page_cache_entries,
        page_cache_bytes,
        docs_index_cache_entries,
        docs_index_cache_bytes,
        search_cache_entries,
        search_cache_bytes,
        evidence_bytes,
        artifacts_bytes,
        cef_cache_bytes,
        data_bytes,
        stats_bytes,
        stats_months,
        failure_log_entries,
        history_bytes,
        history_files,
        other_bytes,
        total_bytes,
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn macos_bulk_walk_matches_portable_walk_with_sparse_symlinks_and_depth_limit() {
        use std::os::unix::fs::symlink;
        let scratch = crate::evidence::tests::StateDirectory::new();
        let root = scratch.path().to_path_buf();
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("small.txt"), b"hello world").unwrap();
        std::fs::write(root.join("a/medium.bin"), vec![0x42u8; 8192]).unwrap();
        std::fs::write(root.join("a/b/c/leaf.txt"), b"deep leaf").unwrap();

        // Sparse 64 MiB hole with zero allocated blocks.
        let sparse = std::fs::File::create(root.join("a/sparse.bin")).unwrap();
        sparse.set_len(64 * 1024 * 1024).unwrap();
        drop(sparse);

        // External target that symlinks must never traverse or count.
        let outside = crate::evidence::tests::StateDirectory::new();
        let external = outside.path().to_path_buf();
        std::fs::write(external.join("outside.bin"), vec![0x99u8; 16384]).unwrap();
        symlink(external.join("outside.bin"), root.join("link_file")).unwrap();
        symlink(&external, root.join("link_dir")).unwrap();

        // Depth beyond MAX_STORAGE_WALK_DEPTH must be ignored identically.
        let mut deep = root.clone();
        for i in 0..=(MAX_STORAGE_WALK_DEPTH + 2) {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("too_deep.bin"), vec![0x77u8; 4096]).unwrap();

        let portable = dir_size_bounded_portable(&root, 0);
        let bulk = dir_size_bounded_macos_dir(&root, 0).expect("getattrlistbulk succeeds on macOS");
        assert_eq!(bulk, portable);
        assert!(bulk >= 8192 + 11 + 9);
        assert!(bulk < 1024 * 1024, "sparse + symlink targets excluded");
    }
}
