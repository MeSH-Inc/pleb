//! Anchored private segmented JSONL persistence for `<state_dir>/history/`.
//!
//! Security & durability invariants:
//! - Anchored directory descriptors (`src/anchored_file.rs`) on Unix (`0o700` dirs,
//!   `0o600` single-linked current-user regular files, `O_NOFOLLOW`).
//! - Fail-closed configuration: corrupt JSON, bad `schema_version`, out-of-range
//!   limits, or unrecognized `PLEB_HISTORY` values resolve to `HistoryMode::Off`.
//! - Stable advisory lock inode (`history.lock`) preserved across `clear`.
//! - Bounded non-blocking lock acquisition for hot-path appends (never stalls MCP
//!   or CLI callers; increments `dropped_records` on contention).
//! - Monotonic generation counter in `meta.json` prevents pre-`clear` in-flight
//!   acquisitions from committing afterward.
//! - Trailing-newline verification before append prevents prior crashed writes from
//!   corrupting subsequent lines.
//! - Forward compatibility: valid JSON lines with `v > HISTORY_SCHEMA_VERSION` are
//!   preserved byte-for-byte during non-reset maintenance/delete rewrites.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use ring::rand::{SecureRandom, SystemRandom};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::calendar::now_unix_secs;
use crate::fs_private::{scan_jsonl_lines, write_anchored_parts_atomic};

use super::model::{
    encode_ts_ms_base36, parse_history_id_ts_ms, sanitize_history_tag, EffectiveHistoryConfig,
    HistoryConfig, HistoryConfigSource, HistoryHealth, HistoryMeta, HistoryMode, HistoryRecord,
    HistoryStorageFootprint, SegmentMeta, HISTORY_CONFIG_SCHEMA_VERSION, HISTORY_ENV,
    HISTORY_META_SCHEMA_VERSION, HISTORY_SCHEMA_VERSION, HISTORY_TAG_ENV, LOW_WATER_DENOMINATOR,
    LOW_WATER_NUMERATOR, MAX_RETENTION_DAYS, MAX_TOTAL_BYTES, MIN_MAX_TOTAL_BYTES,
    MIN_RETENTION_DAYS, SEGMENT_ROTATE_BYTES,
};
use super::redact::{
    normalize_domain_pattern, record_primary_matches_domain, scrub_nested_domain_entries,
};

pub const HISTORY_DIR_NAME: &str = "history";
const SEGMENTS_DIR_NAME: &str = "segments";
const CONFIG_FILE_NAME: &str = "config.json";
const KEY_FILE_NAME: &str = "key.bin";
const META_FILE_NAME: &str = "meta.json";
const LOCK_FILE_NAME: &str = "history.lock";

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_META_BYTES: u64 = 4 * 1024 * 1024;
const MAX_KEY_BYTES: usize = 32;
/// Longest a fetch waits to record its history entry, covering both the in-process queue and
/// `history.lock`.
const HOT_APPEND_MAX_WAIT: Duration = Duration::from_millis(250);

/// Queue for writers inside this process, one per history directory. Parallel MCP calls wait
/// here and wake in turn, instead of all polling `history.lock` and dropping records.
#[derive(Default)]
struct HistoryWriterQueue {
    busy: Mutex<bool>,
    freed: Condvar,
}

/// Holds this process's turn to write; the next writer wakes when it drops.
struct HistoryWriterTurn(Arc<HistoryWriterQueue>);

impl Drop for HistoryWriterTurn {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.freed.notify_one();
    }
}

fn wait_for_history_turn(dir_path: &Path, deadline: Instant) -> Option<HistoryWriterTurn> {
    static QUEUES: OnceLock<Mutex<HashMap<PathBuf, Arc<HistoryWriterQueue>>>> = OnceLock::new();
    let key = std::fs::canonicalize(dir_path).unwrap_or_else(|_| dir_path.to_path_buf());
    let queue = Arc::clone(
        QUEUES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default(),
    );
    let busy = queue.busy.lock().unwrap_or_else(|e| e.into_inner());
    let remaining = deadline.saturating_duration_since(Instant::now());
    let (mut busy, _) = queue
        .freed
        .wait_timeout_while(busy, remaining, |busy| *busy)
        .unwrap_or_else(|e| e.into_inner());
    if *busy {
        return None;
    }
    *busy = true;
    drop(busy);
    Some(HistoryWriterTurn(queue))
}

pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn history_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(HISTORY_DIR_NAME)
}

pub fn history_config_path(state_dir: &Path) -> PathBuf {
    history_dir(state_dir).join(CONFIG_FILE_NAME)
}

/// Summary returned by `pleb history delete`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteOutcome {
    pub removed_records: usize,
    pub updated_records: usize,
    pub removed_nested_items: usize,
    pub preserved_future_records: usize,
    pub removed_segments: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segment_errors: Vec<String>,
}

/// Summary returned by `pleb history prune`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PruneOutcome {
    pub cutoff_ts: u64,
    pub removed_records: usize,
    pub removed_segments: usize,
    pub preserved_future_records: usize,
    pub bytes_reclaimed: u64,
}

/// Summary returned by `pleb history clear`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClearOutcome {
    pub cleared_segments: usize,
    pub bytes_reclaimed: u64,
    pub generation: u64,
    pub config_reset: bool,
    pub key_reset: bool,
}

/// Classification of one raw JSONL line during forward-compatible parsing.
#[derive(Debug)]
pub(crate) enum ParsedSegmentLine {
    Known(Box<HistoryRecord>),
    UnsupportedFutureVersion(Vec<u8>),
    Malformed,
}

#[derive(Deserialize)]
struct VersionPeek<'a> {
    #[serde(borrow)]
    v: Option<&'a serde_json::value::RawValue>,
}

pub(crate) fn parse_segment_line(raw: &[u8]) -> ParsedSegmentLine {
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() {
        return ParsedSegmentLine::Malformed;
    }
    match serde_json::from_slice::<HistoryRecord>(trimmed) {
        Ok(rec) if rec.is_consistent() => return ParsedSegmentLine::Known(Box::new(rec)),
        Ok(rec) if rec.v > HISTORY_SCHEMA_VERSION => {
            return ParsedSegmentLine::UnsupportedFutureVersion(raw.to_vec());
        }
        Ok(_) => return ParsedSegmentLine::Malformed,
        Err(_) => {}
    }
    // Peek version only when full decode fails so normal reads decode each line once.
    if let Ok(peek) = serde_json::from_slice::<VersionPeek>(trimmed) {
        if let Some(v) = peek.v {
            let digits = v.get();
            // Future positive integers need not fit today's u32 (or even a u64).
            if digits.bytes().all(|b| b.is_ascii_digit())
                && digits
                    .parse::<u32>()
                    .map_or(true, |n| n > HISTORY_SCHEMA_VERSION)
            {
                return ParsedSegmentLine::UnsupportedFutureVersion(raw.to_vec());
            }
        }
    }
    ParsedSegmentLine::Malformed
}

/// Scans raw JSONL line slices without stripping surrounding whitespace or line termination
/// (`\n`, `\r\n`, or missing EOF newline) so unknown future-version records survive byte-for-byte.
fn scan_raw_jsonl_lines<E: From<io::Error>, F>(file: File, mut f: F) -> std::result::Result<(), E>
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
        if !f(&buf)? {
            break;
        }
    }
    Ok(())
}

fn push_jsonl_separator_if_needed(out: &mut Vec<u8>) {
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
}

fn validate_and_normalize_config(cfg: &mut HistoryConfig) -> Result<()> {
    if cfg.schema_version != HISTORY_CONFIG_SCHEMA_VERSION {
        return Err(anyhow!(
            "unsupported history config schema_version {} (supported: {HISTORY_CONFIG_SCHEMA_VERSION})",
            cfg.schema_version
        ));
    }
    if !(MIN_RETENTION_DAYS..=MAX_RETENTION_DAYS).contains(&cfg.retention_days) {
        return Err(anyhow!(
            "history retention_days {} out of range ({MIN_RETENTION_DAYS}..={MAX_RETENTION_DAYS})",
            cfg.retention_days
        ));
    }
    if !(MIN_MAX_TOTAL_BYTES..=MAX_TOTAL_BYTES).contains(&cfg.max_total_bytes) {
        return Err(anyhow!(
            "history max_total_bytes {} out of range ({MIN_MAX_TOTAL_BYTES}..={MAX_TOTAL_BYTES})",
            cfg.max_total_bytes
        ));
    }
    let mut normalized = Vec::with_capacity(cfg.exclude_domains.len());
    for raw in &cfg.exclude_domains {
        let norm = normalize_domain_pattern(raw)
            .ok_or_else(|| anyhow!("invalid exclude_domains rule in history config: {raw:?}"))?;
        normalized.push(norm);
    }
    normalized.sort();
    normalized.dedup();
    cfg.exclude_domains = normalized;
    Ok(())
}

// ---------------------------------------------------------------------------
// Anchored directory primitives (Unix)
// ---------------------------------------------------------------------------

mod anchored {
    use super::*;
    use crate::anchored_file::{
        ensure_private_directory_fd, is_private_regular_file, open_at, open_state_directory,
        owned_by_current_user, read_at_most, DIRECTORY_FLAGS, PRIVATE_FILE_FLAGS,
    };

    pub struct AnchoredDir(File);

    impl AnchoredDir {
        pub fn open_readonly(path: &Path) -> io::Result<Option<Self>> {
            match open_state_directory(path) {
                Ok(file) => {
                    Self::verify_dir(&file)?;
                    Ok(Some(Self(file)))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }

        pub fn open_or_create(path: &Path) -> io::Result<Self> {
            let file = ensure_private_directory_fd(path)?;
            Self::verify_dir(&file)?;
            Ok(Self(file))
        }

        fn verify_dir(file: &File) -> io::Result<()> {
            let meta = file.metadata()?;
            if !meta.is_dir()
                || !owned_by_current_user(&meta)
                || meta.mode() & 0o077 != 0
                || meta.nlink() == 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "history directory failed private ownership verification",
                ));
            }
            Ok(())
        }

        pub fn list_names(&self) -> io::Result<Vec<String>> {
            // SAFETY: dup creates an independent descriptor so closedir never closes self.0.
            let dup_fd = unsafe { libc::dup(self.0.as_raw_fd()) };
            if dup_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: dup_fd is a valid open directory descriptor owned exclusively here.
            let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
            if dir_ptr.is_null() {
                let err = io::Error::last_os_error();
                unsafe { libc::close(dup_fd) };
                return Err(err);
            }
            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    unsafe { libc::closedir(self.0) };
                }
            }
            let _guard = DirGuard(dir_ptr);
            let mut names = Vec::new();
            loop {
                // SAFETY: readdir returns null on EOF or error; errno cleared beforehand.
                #[cfg(target_os = "macos")]
                let errno_ptr = unsafe { libc::__error() };
                #[cfg(not(target_os = "macos"))]
                let errno_ptr = unsafe { libc::__errno_location() };
                unsafe { *errno_ptr = 0 };
                let entry = unsafe { libc::readdir(dir_ptr) };
                if entry.is_null() {
                    let err_no = unsafe { *errno_ptr };
                    if err_no != 0 {
                        return Err(io::Error::from_raw_os_error(err_no));
                    }
                    break;
                }
                let name_c = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                let bytes = name_c.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                if let Ok(name) = std::str::from_utf8(bytes) {
                    names.push(name.to_string());
                }
            }
            names.sort();
            Ok(names)
        }

        pub fn stat_nofollow(&self, name: &str) -> io::Result<libc::stat> {
            let cname = CString::new(name)?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: self.0 is a valid directory FD and cname is NUL-terminated.
            if unsafe {
                libc::fstatat(
                    self.0.as_raw_fd(),
                    cname.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(st)
        }

        pub fn open_child_dir_readonly(&self, name: &str) -> io::Result<Option<Self>> {
            let cname = CString::new(name)?;
            match open_at(&self.0, &cname, DIRECTORY_FLAGS, 0) {
                Ok(file) => {
                    Self::verify_dir(&file)?;
                    Ok(Some(Self(file)))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }

        pub fn open_or_create_child_dir(&self, name: &str) -> io::Result<Self> {
            if let Some(existing) = self.open_child_dir_readonly(name)? {
                return Ok(existing);
            }
            let cname = CString::new(name)?;
            // SAFETY: self.0 owns a valid directory FD and cname is NUL-terminated.
            if unsafe { libc::mkdirat(self.0.as_raw_fd(), cname.as_ptr(), 0o700) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
            let file = open_at(&self.0, &cname, DIRECTORY_FLAGS, 0)?;
            Self::verify_dir(&file)?;
            self.0.sync_all()?;
            Ok(Self(file))
        }

        fn open_private_at(
            &self,
            name: &str,
            flags: libc::c_int,
            mode: libc::mode_t,
            optional: bool,
        ) -> io::Result<Option<File>> {
            let cname = CString::new(name)?;
            let file = match open_at(&self.0, &cname, flags | PRIVATE_FILE_FLAGS, mode) {
                Ok(f) => f,
                Err(e) if optional && e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            if !is_private_regular_file(&file.metadata()?) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing non-private or hard-linked history file {name}"),
                ));
            }
            Ok(Some(file))
        }

        pub fn read_file_optional(
            &self,
            name: &str,
            max_bytes: u64,
        ) -> io::Result<Option<Vec<u8>>> {
            let Some(file) = self.open_file_read(name)? else {
                return Ok(None);
            };
            let len = file.metadata()?.len();
            if len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("history file {name} exceeds {max_bytes} B limit"),
                ));
            }
            let bytes = read_at_most(&file, len, max_bytes + 1)?;
            if bytes.len() as u64 > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("history file {name} exceeded {max_bytes} B limit during read"),
                ));
            }
            Ok(Some(bytes))
        }

        pub fn open_file_read(&self, name: &str) -> io::Result<Option<File>> {
            self.open_private_at(name, libc::O_RDONLY, 0, true)
        }

        pub fn open_file_append(&self, name: &str) -> io::Result<File> {
            Ok(self
                .open_private_at(name, libc::O_RDWR | libc::O_CREAT, 0o600, false)?
                .expect("non-optional open returns file"))
        }

        pub fn write_file_atomic(&self, name: &str, bytes: &[u8], sync: bool) -> io::Result<()> {
            write_anchored_parts_atomic(&self.0, name, &[bytes], sync)
        }

        pub fn unlink(&self, name: &str) -> io::Result<()> {
            let cname = CString::new(name)?;
            // SAFETY: self.0 is a valid directory FD and cname is NUL-terminated.
            if unsafe { libc::unlinkat(self.0.as_raw_fd(), cname.as_ptr(), 0) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
            Ok(())
        }

        pub fn sync(&self) -> io::Result<()> {
            self.0.sync_all()
        }

        pub fn open_lock_file(&self, name: &str) -> io::Result<File> {
            self.open_file_append(name)
        }
    }

    pub fn flock_exclusive_blocking(file: &File) -> io::Result<()> {
        file.lock()
    }

    pub fn flock_exclusive_bounded(file: &File, max_wait: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + max_wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(true),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
        }
    }
}

use anchored::{flock_exclusive_blocking, flock_exclusive_bounded, AnchoredDir};

/// Guard holding the stable `history.lock` exclusive flock.
struct HistoryLockGuard {
    _file: File,
}

fn acquire_history_lock_blocking(dir: &AnchoredDir) -> Result<HistoryLockGuard> {
    let file = dir.open_lock_file(LOCK_FILE_NAME)?;
    flock_exclusive_blocking(&file)?;
    Ok(HistoryLockGuard { _file: file })
}

fn acquire_history_lock_bounded(
    dir: &AnchoredDir,
    max_wait: Duration,
) -> Result<Option<HistoryLockGuard>> {
    let file = dir.open_lock_file(LOCK_FILE_NAME)?;
    if flock_exclusive_bounded(&file, max_wait)? {
        Ok(Some(HistoryLockGuard { _file: file }))
    } else {
        Ok(None)
    }
}

fn read_config_from_dir(dir: &AnchoredDir) -> Result<Option<HistoryConfig>> {
    read_config_bounded(dir, MAX_CONFIG_BYTES)
}

fn read_config_bounded(dir: &AnchoredDir, limit: u64) -> Result<Option<HistoryConfig>> {
    let Some(bytes) = dir.read_file_optional(CONFIG_FILE_NAME, limit)? else {
        return Ok(None);
    };
    let mut cfg: HistoryConfig = serde_json::from_slice(&bytes)?;
    validate_and_normalize_config(&mut cfg)?;
    Ok(Some(cfg))
}

enum MetaLoad {
    Loaded(HistoryMeta),
    Missing,
    Corrupt { peeked_generation: u64 },
}

fn peek_json_u64_field(bytes: &[u8], key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let pos = bytes
        .windows(needle.len())
        .position(|w| w == needle.as_bytes())?;
    let rest = bytes[pos + needle.len()..]
        .trim_ascii_start()
        .strip_prefix(b":")?
        .trim_ascii_start();
    let end = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    (end > 0)
        .then(|| std::str::from_utf8(&rest[..end]).ok()?.parse().ok())
        .flatten()
}

fn read_meta_raw(dir: &AnchoredDir) -> Result<MetaLoad> {
    let Some(bytes) = dir.read_file_optional(META_FILE_NAME, MAX_META_BYTES)? else {
        return Ok(MetaLoad::Missing);
    };
    match serde_json::from_slice::<HistoryMeta>(&bytes) {
        Ok(meta) if meta.schema_version == HISTORY_META_SCHEMA_VERSION => {
            let mut names = std::collections::HashSet::new();
            if meta.generation == 0
                || meta.segments.iter().any(|s| {
                    !is_segment_filename(&s.name)
                        || !names.insert(&s.name)
                        || s.min_ts_ms > s.max_ts_ms
                })
            {
                return Err(anyhow!("invalid history generation or segment index"));
            }
            Ok(MetaLoad::Loaded(meta))
        }
        Ok(meta) => Err(anyhow!(
            "unsupported history meta schema_version {} (supported: {HISTORY_META_SCHEMA_VERSION})",
            meta.schema_version
        )),
        Err(error) => {
            // Retain structurally incompatible JSON instead of rebuilding it
            // as if it were a torn write and discarding unknown fields.
            if serde_json::from_slice::<&serde_json::value::RawValue>(&bytes).is_ok() {
                return Err(error.into());
            }
            let schema_v = peek_json_u64_field(&bytes, "schema_version");
            let peeked_generation = peek_json_u64_field(&bytes, "generation").unwrap_or(0);
            if let Some(v) = schema_v {
                if v != u64::from(HISTORY_META_SCHEMA_VERSION) {
                    return Err(anyhow!(
                        "unsupported history meta schema_version {v} (supported: {HISTORY_META_SCHEMA_VERSION})"
                    ));
                }
            }
            Ok(MetaLoad::Corrupt { peeked_generation })
        }
    }
}

fn is_segment_filename(name: &str) -> bool {
    name.starts_with("seg_") && name.ends_with(".jsonl") && !name.contains(['/', '\0'])
}

fn parse_segment_seq(name: &str) -> Option<u64> {
    let stem = name.strip_prefix("seg_")?.strip_suffix(".jsonl")?;
    let (_, seq_str) = stem.rsplit_once('_')?;
    seq_str.parse::<u64>().ok()
}

#[cfg(test)]
thread_local! {
    static FAIL_SUMMARY_AFTER: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Only return a summary after consuming the entire segment. Publishing a
/// partial timestamp range with the full file length would suppress retries.
fn summarize_segment(seg_dir: &AnchoredDir, name: &str) -> Result<SegmentMeta> {
    let file = seg_dir
        .open_file_read(name)?
        .ok_or_else(|| anyhow!("missing history segment {name}"))?;
    let expected = file.metadata()?.len();
    let mut bytes = 0u64;
    let mut min_ts = u64::MAX;
    let mut max_ts = 0u64;
    let mut entries = 0u64;
    scan_raw_jsonl_lines::<io::Error, _>(file, |raw| {
        #[cfg(test)]
        if FAIL_SUMMARY_AFTER.get() == Some(entries) {
            FAIL_SUMMARY_AFTER.set(None);
            return Err(io::Error::other("interrupted segment scan"));
        }
        bytes += raw.len() as u64;
        match parse_segment_line(raw) {
            ParsedSegmentLine::Known(rec) => {
                min_ts = min_ts.min(rec.ts_ms);
                max_ts = max_ts.max(rec.ts_ms);
                entries += 1;
            }
            ParsedSegmentLine::UnsupportedFutureVersion(_) => entries += 1,
            ParsedSegmentLine::Malformed => {}
        }
        Ok(true)
    })?;
    if bytes != expected {
        return Err(anyhow!("history segment {name} changed during scan"));
    }
    Ok(SegmentMeta {
        name: name.to_string(),
        min_ts_ms: if min_ts == u64::MAX { 0 } else { min_ts },
        max_ts_ms: max_ts,
        bytes,
        entries,
        extensions: Default::default(),
    })
}

/// Adopt unindexed segments left by a writer interrupted before publishing meta.json.
fn adopt_unlisted_segments(seg_dir: &AnchoredDir, meta: &mut HistoryMeta) -> Result<bool> {
    let listed: std::collections::HashSet<&str> =
        meta.segments.iter().map(|s| s.name.as_str()).collect();
    let mut adopted = Vec::new();
    for name in seg_dir.list_names()? {
        if !is_segment_filename(&name) || listed.contains(name.as_str()) {
            continue;
        }
        if let Some(seq) = parse_segment_seq(&name) {
            meta.next_seq = meta.next_seq.max(seq.saturating_add(1));
        }
        adopted.push(summarize_segment(seg_dir, &name)?);
    }
    if adopted.is_empty() {
        return Ok(false);
    }
    meta.segments.extend(adopted);
    meta.segments.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(true)
}

/// Reconcile interrupted appends and unfinished deletions. Only the tail
/// can have an ordinary in-flight append during a locked recording attempt.
fn reconcile_listed_segments(
    seg_dir: &AnchoredDir,
    meta: &mut HistoryMeta,
    all: bool,
) -> Result<bool> {
    let start = if all {
        0
    } else {
        meta.segments.len().saturating_sub(1)
    };
    let mut dirty = false;
    let mut missing = std::collections::HashSet::new();
    for seg in &mut meta.segments[start..] {
        let st = match seg_dir.stat_nofollow(&seg.name) {
            Ok(st) => st,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                missing.insert(seg.name.clone());
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(anyhow!("invalid history segment {}", seg.name));
        }
        if u64::try_from(st.st_size)? != seg.bytes {
            let mut fresh = summarize_segment(seg_dir, &seg.name)?;
            fresh.extensions = std::mem::take(&mut seg.extensions);
            *seg = fresh;
            dirty = true;
        }
    }
    if !missing.is_empty() {
        meta.segments.retain(|s| !missing.contains(&s.name));
        dirty = true;
    }
    Ok(dirty)
}

/// Loads `meta.json` fallibly using one canonical rebuild formula shared by both read-only
/// probes and locked writes:
/// - Refuses unsupported future `meta.schema_version` or unreadable metadata errors.
/// - Rebuilds inventory from `segments/` via anchored directory fd when missing or corrupt,
///   advancing `generation` past any known/peeked value identically for readers and writers.
fn load_meta_common(dir: &AnchoredDir, adopt_all: bool) -> Result<(HistoryMeta, bool)> {
    match read_meta_raw(dir)? {
        MetaLoad::Loaded(mut meta) => {
            let mut dirty = false;
            if let Some(seg_dir) = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)? {
                if adopt_all {
                    dirty |= adopt_unlisted_segments(&seg_dir, &mut meta)?;
                }
                dirty |= reconcile_listed_segments(&seg_dir, &mut meta, adopt_all)?;
            }
            Ok((meta, dirty))
        }
        MetaLoad::Missing => {
            let mut meta = HistoryMeta::default();
            let mut dirty = false;
            if let Some(seg_dir) = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)? {
                dirty = adopt_unlisted_segments(&seg_dir, &mut meta)?;
                if dirty {
                    meta.generation = meta.generation.saturating_add(1);
                }
            }
            Ok((meta, dirty))
        }
        MetaLoad::Corrupt { peeked_generation } => {
            let mut meta = HistoryMeta {
                generation: peeked_generation.max(1).saturating_add(1),
                ..HistoryMeta::default()
            };
            if let Some(seg_dir) = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)? {
                adopt_unlisted_segments(&seg_dir, &mut meta)?;
            }
            Ok((meta, true))
        }
    }
}

fn load_meta_for_write(dir: &AnchoredDir, adopt_all: bool) -> Result<(HistoryMeta, bool)> {
    load_meta_common(dir, adopt_all)
}

fn load_meta_readonly(dir: &AnchoredDir) -> Result<HistoryMeta> {
    load_meta_common(dir, true).map(|(meta, _)| meta)
}

fn write_meta_to_dir(dir: &AnchoredDir, meta: &HistoryMeta, sync: bool) -> Result<()> {
    let bytes = serde_json::to_vec(meta)?;
    if bytes.len() as u64 > MAX_META_BYTES {
        return Err(anyhow!("history metadata exceeds {MAX_META_BYTES} bytes"));
    }
    dir.write_file_atomic(META_FILE_NAME, &bytes, sync)?;
    Ok(())
}

/// Read-only resolution of effective history configuration (`fail-closed`).
///
/// Never creates `<state_dir>/history/` or mutates any files.
pub fn resolve_history_config(state_dir: &Path) -> EffectiveHistoryConfig {
    let env_val = std::env::var(HISTORY_ENV).ok();
    let active_tag = std::env::var(HISTORY_TAG_ENV)
        .ok()
        .and_then(|raw| sanitize_history_tag(&raw));
    resolve_history_config_with_env(state_dir, env_val.as_deref(), active_tag)
}

pub fn resolve_history_config_with_env(
    state_dir: &Path,
    env_mode: Option<&str>,
    active_tag: Option<String>,
) -> EffectiveHistoryConfig {
    let config_path = history_config_path(state_dir).display().to_string();

    let (persisted_cfg, persisted_err, health) =
        match AnchoredDir::open_readonly(&history_dir(state_dir)) {
            Ok(Some(dir)) => {
                let (health, meta_err) = match load_meta_readonly(&dir) {
                    Ok(meta) => (meta_to_health(&meta), None),
                    Err(err) => (
                        HistoryHealth::default(),
                        Some(("meta.json", err.to_string())),
                    ),
                };
                match read_config_from_dir(&dir) {
                    Ok(Some(cfg)) => (Some(cfg), meta_err, health),
                    Ok(None) => (None, meta_err, health),
                    Err(err) => (None, Some(("config.json", err.to_string())), health),
                }
            }
            Ok(None) => (None, None, HistoryHealth::default()),
            Err(err) => (
                None,
                Some(("history directory", err.to_string())),
                HistoryHealth::default(),
            ),
        };

    // Fail closed if persisted config.json or meta.json is unreadable, corrupt, or unsupported — even if
    // `PLEB_HISTORY` is set, so corrupt `exclude_domains` cannot be silently dropped.
    if let Some((file_name, err)) = persisted_err {
        let fallback = HistoryConfig::default();
        return EffectiveHistoryConfig {
            mode: HistoryMode::Off,
            source: HistoryConfigSource::FailClosed,
            persisted_mode: HistoryMode::Off,
            record_queries: fallback.record_queries,
            record_excerpts: false,
            include_local: false,
            retention_days: fallback.retention_days,
            max_total_bytes: fallback.max_total_bytes,
            exclude_domains: Vec::new(),
            config_path,
            active_tag,
            warning: Some(format!(
                "history disabled (fail-closed): invalid {file_name}: {err}"
            )),
            health,
        };
    }

    let (cfg, persisted_exists) = match persisted_cfg {
        Some(c) => (c, true),
        None => (HistoryConfig::default(), false),
    };

    let (mode, source, warning) = match env_mode {
        Some(raw) => match HistoryMode::parse_strict(raw) {
            Some(parsed) => (parsed, HistoryConfigSource::Env, None),
            None => (
                HistoryMode::Off,
                HistoryConfigSource::FailClosed,
                Some(format!(
                    "history disabled (fail-closed): unrecognized {HISTORY_ENV} value"
                )),
            ),
        },
        None if persisted_exists => (cfg.mode, HistoryConfigSource::Config, None),
        None => (HistoryMode::Off, HistoryConfigSource::Default, None),
    };

    let warning = warning.or_else(|| (health.total_bytes > cfg.max_total_bytes).then(|| format!(
        "history exceeds its byte cap by {} bytes. Opaque records are retained until explicit clear.",
        health.total_bytes - cfg.max_total_bytes
    )));
    EffectiveHistoryConfig {
        mode,
        source,
        persisted_mode: cfg.mode,
        record_queries: cfg.record_queries,
        record_excerpts: cfg.effective_record_excerpts(mode),
        include_local: cfg.include_local,
        retention_days: cfg.retention_days,
        max_total_bytes: cfg.max_total_bytes,
        exclude_domains: cfg.exclude_domains,
        config_path,
        active_tag,
        warning,
        health,
    }
}

fn meta_to_health(meta: &HistoryMeta) -> HistoryHealth {
    let total_bytes: u64 = meta
        .segments
        .iter()
        .map(|s| s.bytes)
        .fold(0, u64::saturating_add);
    let estimated_entries: u64 = meta
        .segments
        .iter()
        .map(|s| s.entries)
        .fold(0, u64::saturating_add);
    let earliest_ts = meta.segments.iter().map(|s| s.min_ts_ms / 1000).min();
    let latest_ts = meta.segments.iter().map(|s| s.max_ts_ms / 1000).max();
    HistoryHealth {
        generation: meta.generation,
        dropped_records: meta.dropped_records,
        segment_count: meta.segments.len(),
        total_bytes,
        estimated_entries,
        earliest_ts,
        latest_ts,
    }
}

/// Updates persisted `<state_dir>/history/config.json` atomically (`0o600`, `fsync`).
#[derive(Debug, Clone, Default)]
pub struct HistoryConfigUpdate {
    pub mode: Option<HistoryMode>,
    pub record_queries: Option<bool>,
    pub record_excerpts: Option<Option<bool>>,
    pub include_local: Option<bool>,
    pub retention_days: Option<u32>,
    pub max_total_bytes: Option<u64>,
    pub add_exclude_domains: Vec<String>,
    pub clear_exclude_domains: bool,
}

pub fn update_history_config(
    state_dir: &Path,
    update: HistoryConfigUpdate,
) -> Result<EffectiveHistoryConfig> {
    let dir = AnchoredDir::open_or_create(&history_dir(state_dir))?;
    let _lock = acquire_history_lock_blocking(&dir)?;
    // Older writers could produce an oversized exclusion list. Only an
    // explicit reset of that list may read a larger, still bounded config.
    let read_limit = if update.clear_exclude_domains {
        MAX_META_BYTES
    } else {
        MAX_CONFIG_BYTES
    };
    let mut cfg = read_config_bounded(&dir, read_limit)?.unwrap_or_default();

    if let Some(mode) = update.mode {
        cfg.mode = mode;
    }
    if let Some(rq) = update.record_queries {
        cfg.record_queries = rq;
    }
    if let Some(re) = update.record_excerpts {
        cfg.record_excerpts = re;
    }
    if let Some(il) = update.include_local {
        cfg.include_local = il;
    }
    if let Some(days) = update.retention_days {
        cfg.retention_days = days;
    }
    if let Some(max_bytes) = update.max_total_bytes {
        cfg.max_total_bytes = max_bytes;
    }
    if update.clear_exclude_domains {
        cfg.exclude_domains.clear();
    }
    cfg.exclude_domains.extend(update.add_exclude_domains);
    validate_and_normalize_config(&mut cfg).map_err(super::invalid_input)?;

    let encoded = serde_json::to_vec_pretty(&cfg)?;
    if encoded.len() as u64 > MAX_CONFIG_BYTES {
        return Err(super::invalid_input(format!(
            "history config exceeds {MAX_CONFIG_BYTES} bytes"
        )));
    }
    dir.write_file_atomic(CONFIG_FILE_NAME, &encoded, true)?;
    drop(_lock);
    Ok(resolve_history_config(state_dir))
}

/// Loads `<state_dir>/history/key.bin` read-only (never creates files).
pub fn load_hmac_key_readonly(state_dir: &Path) -> Option<[u8; MAX_KEY_BYTES]> {
    let dir = AnchoredDir::open_readonly(&history_dir(state_dir)).ok()??;
    let bytes = dir
        .read_file_optional(KEY_FILE_NAME, MAX_KEY_BYTES as u64)
        .ok()??;
    let arr: [u8; MAX_KEY_BYTES] = bytes.try_into().ok()?;
    Some(arr)
}

fn load_or_create_hmac_key_locked(dir: &AnchoredDir) -> Result<[u8; MAX_KEY_BYTES]> {
    if let Some(bytes) = dir.read_file_optional(KEY_FILE_NAME, MAX_KEY_BYTES as u64)? {
        if let Ok(arr) = <[u8; MAX_KEY_BYTES]>::try_from(bytes) {
            return Ok(arr);
        }
    }
    let mut key = [0u8; MAX_KEY_BYTES];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("failed to generate history HMAC key"))?;
    dir.write_file_atomic(KEY_FILE_NAME, &key, true)?;
    Ok(key)
}

/// Pre-acquisition snapshot of effective history recording authorization, mode, tag, and
/// generation counter.
///
/// Captured once before acquisition so:
/// - Hot paths do not repeatedly re-read `config.json` / `meta.json`.
/// - Env-enabled first use works even before `<state_dir>/history/` exists on disk.
/// - Concurrent `history clear` during acquisition still rejects stale receipts.
/// - Disabled or fail-closed configurations perform zero subsequent history I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryTicket {
    pub enabled: bool,
    pub expected_generation: Option<u64>,
    pub mode: HistoryMode,
    pub active_tag: Option<String>,
}

impl HistoryTicket {
    pub const DISABLED: Self = Self {
        enabled: false,
        expected_generation: None,
        mode: HistoryMode::Off,
        active_tag: None,
    };

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// Read-only pre-acquisition probe returning a [`HistoryTicket`].
/// Never creates directories or files and fails closed on invalid config/meta.
pub fn capture_history_ticket(state_dir: &Path) -> HistoryTicket {
    let resolved = resolve_history_config(state_dir);
    if let Some(warning) = resolved.warning.as_deref() {
        crate::log::warn!("{warning}");
    }
    if !resolved.mode.is_enabled() {
        return HistoryTicket::DISABLED;
    }
    HistoryTicket {
        enabled: true,
        expected_generation: Some(resolved.health.generation.max(1)),
        mode: resolved.mode,
        active_tag: resolved.active_tag,
    }
}

/// Outcome of one locked history recording attempt.
pub(crate) enum RecordAttempt {
    Recorded(String),
    Skipped,
    Dropped,
    StaleGeneration,
}

/// Single open, single bounded lock, single read of config/meta/key for hot-path recording.
pub(crate) fn record_with_lock<F>(
    state_dir: &Path,
    expected_generation: Option<u64>,
    build: F,
) -> RecordAttempt
where
    F: FnOnce(&HistoryConfig, &[u8; MAX_KEY_BYTES], u64) -> Option<HistoryRecord>,
{
    let hdir = history_dir(state_dir);
    let Ok(dir) = AnchoredDir::open_or_create(&hdir) else {
        return RecordAttempt::Dropped;
    };
    // One deadline covers both waits, so when another process holds the lock, queued writers
    // give up together instead of each waiting the full time in turn.
    let deadline = Instant::now() + HOT_APPEND_MAX_WAIT;
    let Some(_turn) = wait_for_history_turn(&hdir, deadline) else {
        bump_dropped_records_unlocked(&dir);
        return RecordAttempt::Dropped;
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    let Ok(Some(_lock)) = acquire_history_lock_bounded(&dir, remaining) else {
        bump_dropped_records_unlocked(&dir);
        return RecordAttempt::Dropped;
    };
    let cfg = match read_config_from_dir(&dir) {
        Ok(Some(c)) => c,
        Ok(None) => HistoryConfig::default(),
        Err(err) => {
            crate::log::warn!("history write skipped (fail-closed config): {err}");
            return RecordAttempt::Skipped;
        }
    };
    let (mut meta, dirty) = match load_meta_for_write(&dir, false) {
        Ok(m) => m,
        Err(err) => {
            crate::log::warn!("history write skipped (meta error): {err}");
            return RecordAttempt::Dropped;
        }
    };
    if let Some(expected) = expected_generation {
        if expected != 0 && meta.generation != expected {
            if dirty {
                let _ = write_meta_to_dir(&dir, &meta, false);
            }
            return RecordAttempt::StaleGeneration;
        }
    }
    let key = match load_or_create_hmac_key_locked(&dir) {
        Ok(k) => k,
        Err(err) => {
            crate::log::debug!("history key error: {err}");
            meta.dropped_records = meta.dropped_records.saturating_add(1);
            let _ = write_meta_to_dir(&dir, &meta, false);
            return RecordAttempt::Dropped;
        }
    };
    let ts_ms = now_epoch_ms();
    let Some(record) = build(&cfg, &key, ts_ms) else {
        if dirty {
            let _ = write_meta_to_dir(&dir, &meta, false);
        }
        return RecordAttempt::Skipped;
    };
    match append_record_with_meta(&dir, &mut meta, &record, &cfg) {
        Ok(()) => RecordAttempt::Recorded(record.id),
        Err(err) => {
            crate::log::debug!("history write skipped: {err}");
            meta.dropped_records = meta.dropped_records.saturating_add(1);
            let _ = write_meta_to_dir(&dir, &meta, false);
            RecordAttempt::Dropped
        }
    }
}

fn bump_dropped_records_unlocked(dir: &AnchoredDir) {
    let Ok(Some(_lock)) = acquire_history_lock_bounded(dir, Duration::from_millis(5)) else {
        return;
    };
    let Ok((mut meta, _)) = load_meta_for_write(dir, false) else {
        return;
    };
    meta.dropped_records = meta.dropped_records.saturating_add(1);
    let _ = write_meta_to_dir(dir, &meta, false);
}

/// Blocking append used by deterministic tests and synchronous paths.
pub fn append_record_blocking(
    state_dir: &Path,
    record: &HistoryRecord,
    expected_generation: u64,
    config: &HistoryConfig,
) -> Result<bool> {
    let dir = AnchoredDir::open_or_create(&history_dir(state_dir))?;
    let _lock = acquire_history_lock_blocking(&dir)?;
    let (mut meta, _) = load_meta_for_write(&dir, false)?;
    if expected_generation != 0 && meta.generation != expected_generation {
        return Ok(false);
    }
    append_record_with_meta(&dir, &mut meta, record, config)?;
    Ok(true)
}

fn append_record_with_meta(
    dir: &AnchoredDir,
    meta: &mut HistoryMeta,
    record: &HistoryRecord,
    config: &HistoryConfig,
) -> Result<()> {
    if !record.is_consistent() {
        return Err(anyhow!(
            "invalid history receipt identity, timestamp or operation"
        ));
    }
    let seg_dir = dir.open_or_create_child_dir(SEGMENTS_DIR_NAME)?;
    let mut payload = serde_json::to_vec(record)?;
    payload.push(b'\n');

    let rotate = meta
        .segments
        .last()
        .is_none_or(|last| last.bytes >= SEGMENT_ROTATE_BYTES);

    let seg_idx = if rotate {
        let seq = meta.next_seq.max(1);
        meta.next_seq = seq.saturating_add(1);
        let seg_name = format!("seg_{}_{seq:06}.jsonl", encode_ts_ms_base36(record.ts_ms));
        meta.segments.push(SegmentMeta {
            name: seg_name,
            min_ts_ms: record.ts_ms,
            max_ts_ms: record.ts_ms,
            bytes: 0,
            entries: 0,
            extensions: Default::default(),
        });
        meta.segments.len() - 1
    } else {
        meta.segments.len() - 1
    };

    let seg_name = meta.segments[seg_idx].name.clone();
    let mut file = seg_dir.open_file_append(&seg_name)?;
    let len = file.seek(SeekFrom::End(0))?;
    if len > 0 {
        // Trailing-newline check & repair: ensure a prior crashed write never merges with this line.
        file.seek(SeekFrom::End(-1))?;
        let mut last_byte = [0u8; 1];
        file.read_exact(&mut last_byte)?;
        if last_byte[0] != b'\n' {
            file.seek(SeekFrom::End(0))?;
            file.write_all(b"\n")?;
        } else {
            file.seek(SeekFrom::End(0))?;
        }
    }
    file.write_all(&payload)?;
    let new_len = file.metadata()?.len();

    let seg = &mut meta.segments[seg_idx];
    seg.min_ts_ms = seg.min_ts_ms.min(record.ts_ms);
    seg.max_ts_ms = seg.max_ts_ms.max(record.ts_ms);
    seg.bytes = new_len;
    seg.entries = seg.entries.saturating_add(1);

    // Lazy retention & low-water cap enforcement (measured bytes, never per-process counter).
    let now_ms = (now_unix_secs() * 1000).max(record.ts_ms);
    let cutoff_ms = now_ms.saturating_sub(u64::from(config.retention_days) * 86_400_000);
    let total_bytes: u64 = meta
        .segments
        .iter()
        .map(|s| s.bytes)
        .fold(0, u64::saturating_add);
    let needs_retention = meta
        .segments
        .first()
        .is_some_and(|s| s.max_ts_ms < cutoff_ms);
    if needs_retention || total_bytes > config.max_total_bytes {
        enforce_retention_and_cap_locked(&seg_dir, meta, cutoff_ms, config.max_total_bytes)?;
    }

    write_meta_to_dir(dir, meta, false)?;
    Ok(())
}

enum LineAction {
    Keep,
    KeepModified,
    Drop,
}

struct RewriteOutcome {
    kept: Option<SegmentMeta>,
    removed_records: usize,
    updated_records: usize,
    preserved_future_records: usize,
    bytes_reclaimed: u64,
}

/// Unified anchored segment scan/rewrite helper.
/// - Returns `Err` immediately on I/O read errors (never writes a truncated partial buffer).
/// - Skips rewriting when no lines changed (or when the segment already holds only future-version lines).
/// - Preserves unknown future-version records byte-for-byte.
/// - Propagates unlink errors when a segment becomes empty.
fn rewrite_segment<F>(
    seg_dir: &AnchoredDir,
    seg: &SegmentMeta,
    mut transform: F,
) -> Result<Option<RewriteOutcome>>
where
    F: FnMut(&mut HistoryRecord, u64) -> LineAction,
{
    let Some(file) = seg_dir.open_file_read(&seg.name)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    let mut min_ts = u64::MAX;
    let mut max_ts = 0u64;
    let mut entries = 0u64;
    let mut removed_records = 0usize;
    let mut updated_records = 0usize;
    let mut preserved_future_records = 0usize;
    let mut dirty = false;

    scan_raw_jsonl_lines::<anyhow::Error, _>(file, |raw| {
        match parse_segment_line(raw) {
            ParsedSegmentLine::Known(mut rec) => match transform(&mut rec, raw.len() as u64) {
                LineAction::Keep => {
                    min_ts = min_ts.min(rec.ts_ms);
                    max_ts = max_ts.max(rec.ts_ms);
                    entries += 1;
                    push_jsonl_separator_if_needed(&mut out);
                    out.extend_from_slice(raw);
                }
                LineAction::KeepModified => {
                    // An older writer cannot safely edit a nested payload if
                    // the typed round trip would erase unrecognized fields.
                    let original: HistoryRecord = serde_json::from_slice(raw)?;
                    if serde_json::to_value(original)?
                        != serde_json::from_slice::<serde_json::Value>(raw)?
                    {
                        return Err(anyhow!(
                            "cannot rewrite history receipt {} without losing fields",
                            rec.id
                        ));
                    }
                    dirty = true;
                    updated_records += 1;
                    min_ts = min_ts.min(rec.ts_ms);
                    max_ts = max_ts.max(rec.ts_ms);
                    entries += 1;
                    push_jsonl_separator_if_needed(&mut out);
                    out.extend_from_slice(&serde_json::to_vec(&rec)?);
                    out.push(b'\n');
                }
                LineAction::Drop => {
                    dirty = true;
                    removed_records += 1;
                }
            },
            ParsedSegmentLine::UnsupportedFutureVersion(bytes) => {
                preserved_future_records += 1;
                entries += 1;
                push_jsonl_separator_if_needed(&mut out);
                out.extend_from_slice(&bytes);
            }
            ParsedSegmentLine::Malformed => out.extend_from_slice(raw),
        }
        Ok(true)
    })?;

    if !dirty {
        return Ok(Some(RewriteOutcome {
            kept: Some(seg.clone()),
            removed_records: 0,
            updated_records: 0,
            preserved_future_records,
            bytes_reclaimed: 0,
        }));
    }

    // Suspect and unrecognized records are kept byte-for-byte for recovery.
    if out.is_empty() {
        seg_dir.unlink(&seg.name)?;
        return Ok(Some(RewriteOutcome {
            kept: None,
            removed_records,
            updated_records,
            preserved_future_records,
            bytes_reclaimed: seg.bytes,
        }));
    }

    seg_dir.write_file_atomic(&seg.name, &out, true)?;
    let new_bytes = out.len() as u64;
    Ok(Some(RewriteOutcome {
        kept: Some(SegmentMeta {
            name: seg.name.clone(),
            min_ts_ms: if min_ts == u64::MAX { 0 } else { min_ts },
            max_ts_ms: max_ts,
            bytes: new_bytes,
            entries,
            extensions: seg.extensions.clone(),
        }),
        removed_records,
        updated_records,
        preserved_future_records,
        bytes_reclaimed: seg.bytes.saturating_sub(new_bytes),
    }))
}

fn enforce_retention_and_cap_locked(
    seg_dir: &AnchoredDir,
    meta: &mut HistoryMeta,
    cutoff_ms: u64,
    max_total_bytes: u64,
) -> Result<PruneOutcome> {
    let mut outcome = PruneOutcome {
        cutoff_ts: cutoff_ms / 1000,
        ..Default::default()
    };
    let mut counted = std::collections::HashSet::new();

    // First expire eligible receipts. Then measure every byte still on
    // disk (including opaque lines) and remove the oldest known receipts
    // until the excess has been reclaimed, even across mixed segments.
    for expire in [true, false] {
        let total = meta
            .segments
            .iter()
            .map(|s| s.bytes)
            .fold(0, u64::saturating_add);
        if !expire && total <= max_total_bytes {
            break;
        }
        let low_water = max_total_bytes.saturating_mul(LOW_WATER_NUMERATOR) / LOW_WATER_DENOMINATOR;
        let mut excess = total.saturating_sub(low_water);
        let mut retained = Vec::with_capacity(meta.segments.len());
        let mut iter = std::mem::take(&mut meta.segments).into_iter();
        while let Some(seg) = iter.next() {
            if (expire && seg.min_ts_ms >= cutoff_ms) || (!expire && excess == 0) {
                retained.push(seg);
                continue;
            }
            let result = rewrite_segment(seg_dir, &seg, |rec, bytes| {
                if (expire && rec.ts_ms < cutoff_ms) || (!expire && excess > 0) {
                    excess = excess.saturating_sub(bytes);
                    LineAction::Drop
                } else {
                    LineAction::Keep
                }
            });
            match result {
                Ok(Some(rw)) => {
                    outcome.removed_records += rw.removed_records;
                    if counted.insert(seg.name) {
                        outcome.preserved_future_records += rw.preserved_future_records;
                    }
                    outcome.bytes_reclaimed += rw.bytes_reclaimed;
                    if let Some(s) = rw.kept {
                        retained.push(s);
                    } else {
                        outcome.removed_segments += 1;
                    }
                }
                Ok(None) => {
                    excess = excess.saturating_sub(seg.bytes);
                    outcome.removed_segments += 1;
                    outcome.bytes_reclaimed += seg.bytes;
                }
                Err(err) => {
                    retained.push(seg);
                    retained.extend(iter);
                    meta.segments = retained;
                    return Err(err);
                }
            }
        }
        meta.segments = retained;
    }
    Ok(outcome)
}

/// Explicitly prunes all records strictly older than `cutoff_ms` (`fsync`ed).
pub fn prune_history_before(state_dir: &Path, cutoff_ms: u64) -> Result<PruneOutcome> {
    prune_history(state_dir, Some(cutoff_ms), now_epoch_ms())
}

/// Resolve an implicit retention policy under the same lock as the deletion.
/// A missing file has a default. An unreadable file has no safe default.
pub fn prune_history(
    state_dir: &Path,
    explicit_cutoff: Option<u64>,
    now_ms: u64,
) -> Result<PruneOutcome> {
    let cutoff =
        |cfg: &HistoryConfig| now_ms.saturating_sub(u64::from(cfg.retention_days) * 86_400_000);
    let Some(dir) = AnchoredDir::open_readonly(&history_dir(state_dir))? else {
        let cutoff_ms = explicit_cutoff.unwrap_or_else(|| cutoff(&HistoryConfig::default()));
        return Ok(PruneOutcome {
            cutoff_ts: cutoff_ms / 1000,
            ..Default::default()
        });
    };
    let _lock = acquire_history_lock_blocking(&dir)?;
    let cutoff_ms = match explicit_cutoff {
        Some(ms) => ms,
        None => cutoff(&read_config_from_dir(&dir)?.unwrap_or_default()),
    };
    let (mut meta, dirty) = load_meta_for_write(&dir, true)?;
    let Some(seg_dir) = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)? else {
        if dirty {
            write_meta_to_dir(&dir, &meta, true)?;
        }
        return Ok(PruneOutcome {
            cutoff_ts: cutoff_ms / 1000,
            ..Default::default()
        });
    };
    let outcome = enforce_retention_and_cap_locked(&seg_dir, &mut meta, cutoff_ms, u64::MAX)?;
    cleanup_temp_files_in(&seg_dir);
    write_meta_to_dir(&dir, &meta, true)?;
    seg_dir.sync()?;
    Ok(outcome)
}

fn rewrite_segments_locked(
    state_dir: &Path,
    error_label: &str,
    mut should_visit: impl FnMut(&SegmentMeta) -> bool,
    mut transform: impl FnMut(&mut HistoryRecord) -> (LineAction, usize),
    pre_check: impl FnOnce(&AnchoredDir, &HistoryMeta) -> Result<()>,
    warnings: Vec<String>,
) -> Result<DeleteOutcome> {
    let Some(dir) = AnchoredDir::open_readonly(&history_dir(state_dir))? else {
        return Ok(DeleteOutcome::default());
    };
    let _lock = acquire_history_lock_blocking(&dir)?;
    let (mut meta, dirty) = load_meta_for_write(&dir, true)?;
    let Some(seg_dir) = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)? else {
        if dirty {
            write_meta_to_dir(&dir, &meta, true)?;
        }
        return Ok(DeleteOutcome::default());
    };
    pre_check(&seg_dir, &meta)?;

    let mut outcome = DeleteOutcome {
        warnings,
        ..Default::default()
    };
    let mut kept_segments = Vec::with_capacity(meta.segments.len());
    for seg in std::mem::take(&mut meta.segments) {
        if !should_visit(&seg) {
            kept_segments.push(seg);
            continue;
        }
        let mut nested_removed_seg = 0usize;
        match rewrite_segment(&seg_dir, &seg, |rec, _| {
            let (action, nested) = transform(rec);
            nested_removed_seg += nested;
            action
        }) {
            Ok(Some(rw)) => {
                outcome.removed_records += rw.removed_records;
                outcome.updated_records += rw.updated_records;
                outcome.removed_nested_items += nested_removed_seg;
                outcome.preserved_future_records += rw.preserved_future_records;
                if let Some(kept) = rw.kept {
                    kept_segments.push(kept);
                } else {
                    outcome.removed_segments += 1;
                }
            }
            Ok(None) => {}
            Err(err) => {
                outcome.segment_errors.push(format!("{}: {err}", seg.name));
                kept_segments.push(seg);
            }
        }
    }
    meta.segments = kept_segments;
    cleanup_temp_files_in(&seg_dir);
    write_meta_to_dir(&dir, &meta, true)?;
    seg_dir.sync()?;

    if !outcome.segment_errors.is_empty() {
        return Err(anyhow!(
            "{error_label}: {}",
            outcome.segment_errors.join("; ")
        ));
    }
    Ok(outcome)
}

/// Surgically deletes records by exact IDs (rejecting malformed IDs and ambiguous duplicates).
pub fn delete_by_ids(state_dir: &Path, ids: &[String]) -> Result<DeleteOutcome> {
    if ids.is_empty() {
        return Err(super::invalid_input(
            "provide at least one history ID or --domain",
        ));
    }
    let mut target_ts = Vec::with_capacity(ids.len());
    for id in ids {
        let ts = parse_history_id_ts_ms(id)
            .ok_or_else(|| super::invalid_input(format!("invalid history ID format: {id}")))?;
        target_ts.push((id.as_str(), ts));
    }
    let overlaps = |seg: &SegmentMeta| {
        target_ts
            .iter()
            .any(|(_, ts)| *ts >= seg.min_ts_ms && *ts <= seg.max_ts_ms)
    };
    rewrite_segments_locked(
        state_dir,
        "partial delete failure across segments",
        overlaps,
        |rec| {
            let action = if target_ts.iter().any(|(id, _)| rec.id == *id) {
                LineAction::Drop
            } else {
                LineAction::Keep
            };
            (action, 0)
        },
        |seg_dir, meta| {
            let mut match_counts = std::collections::BTreeMap::<&str, usize>::new();
            for seg in meta.segments.iter().filter(|s| overlaps(s)) {
                if let Some(file) = seg_dir.open_file_read(&seg.name)? {
                    scan_jsonl_lines::<io::Error, _>(file, |raw| {
                        if let ParsedSegmentLine::Known(rec) = parse_segment_line(raw) {
                            for (id, _) in &target_ts {
                                if rec.id == *id {
                                    *match_counts.entry(id).or_default() += 1;
                                }
                            }
                        }
                        Ok(true)
                    })?;
                }
            }
            for (id, count) in &match_counts {
                if *count > 1 {
                    return Err(anyhow!(
                        "refusing ambiguous delete: history ID {id} matched {count} records"
                    ));
                }
            }
            Ok(())
        },
        Vec::new(),
    )
}

/// Surgically removes all structured receipts and nested items referencing `domain` across
/// every segment. Preserves future-version records byte-for-byte and reports partial errors.
pub fn delete_by_domain(state_dir: &Path, raw_domain: &str) -> Result<DeleteOutcome> {
    let domain = normalize_domain_pattern(raw_domain)
        .ok_or_else(|| super::invalid_input(format!("invalid domain: {raw_domain}")))?;
    rewrite_segments_locked(
        state_dir,
        "partial domain purge failure across segments",
        |_| true,
        |rec| {
            if record_primary_matches_domain(rec, &domain) {
                (LineAction::Drop, 0)
            } else {
                let n = scrub_nested_domain_entries(rec, &domain);
                let action = if n > 0 {
                    LineAction::KeepModified
                } else {
                    LineAction::Keep
                };
                (action, n)
            }
        },
        |_, _| Ok(()),
        vec![
            "Free-text mentions inside unrelated search queries or selectors are not guaranteed scrubbed."
                .to_string(),
        ],
    )
}

/// Clears all history segments, cleans abandoned temp files, and increments the generation counter.
/// Preserves `config.json` and `key.bin` unless `reset_all` is true.
pub fn clear_history(state_dir: &Path, reset_all: bool) -> Result<ClearOutcome> {
    // Another process can hold a first-use ticket with PLEB_HISTORY set
    // even if this process has no config or directory. Clear is explicit
    // and creates only the generation fence and stable lock in that case.
    let dir = AnchoredDir::open_or_create(&history_dir(state_dir))?;
    let _lock = acquire_history_lock_blocking(&dir)?;
    let (mut meta, _) = load_meta_for_write(&dir, true)?;
    meta.generation = meta
        .generation
        .checked_add(1)
        .ok_or_else(|| anyhow!("history generation exhausted"))?;
    write_meta_to_dir(&dir, &meta, true)?;

    let mut cleared_segments = 0usize;
    let mut bytes_reclaimed = 0u64;

    if let Some(seg_dir) = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)? {
        for seg in &meta.segments {
            bytes_reclaimed = bytes_reclaimed.saturating_add(seg.bytes);
            seg_dir.unlink(&seg.name)?;
            cleared_segments += 1;
        }
        // Also unlink any orphan segment or abandoned temp files left on disk.
        for name in seg_dir.list_names()? {
            if name.ends_with(".jsonl") || name.contains(".tmp.") {
                if let Ok(st) = seg_dir.stat_nofollow(&name) {
                    if st.st_size > 0 {
                        bytes_reclaimed = bytes_reclaimed.saturating_add(st.st_size as u64);
                    }
                }
                seg_dir.unlink(&name)?;
            }
        }
        seg_dir.sync()?;
    }

    cleanup_temp_files_in(&dir);

    meta.segments.clear();
    meta.dropped_records = 0;

    let mut config_reset = false;
    let mut key_reset = false;
    if reset_all {
        dir.unlink(CONFIG_FILE_NAME)?;
        dir.unlink(KEY_FILE_NAME)?;
        config_reset = true;
        key_reset = true;
    }

    write_meta_to_dir(&dir, &meta, true)?;
    dir.sync()?;

    Ok(ClearOutcome {
        cleared_segments,
        bytes_reclaimed,
        generation: meta.generation,
        config_reset,
        key_reset,
    })
}

fn cleanup_temp_files_in(dir: &AnchoredDir) {
    let Ok(names) = dir.list_names() else {
        return;
    };
    for name in names {
        if name.starts_with('.') && name.contains(".tmp.") {
            let _ = dir.unlink(&name);
        }
    }
}

/// Computes current disk footprint under `<state_dir>/history/` without creating files.
pub fn compute_storage_footprint(state_dir: &Path) -> HistoryStorageFootprint {
    let Ok(Some(root_dir)) = AnchoredDir::open_readonly(&history_dir(state_dir)) else {
        return HistoryStorageFootprint::default();
    };
    let mut fp = HistoryStorageFootprint::default();
    if let Ok(names) = root_dir.list_names() {
        for name in names {
            let Ok(st) = root_dir.stat_nofollow(&name) else {
                continue;
            };
            let ftype = st.st_mode & libc::S_IFMT;
            if ftype == libc::S_IFREG && st.st_size > 0 {
                fp.bytes = fp.bytes.saturating_add(st.st_size as u64);
            } else if ftype == libc::S_IFDIR && name == SEGMENTS_DIR_NAME {
                if let Ok(Some(seg_dir)) = root_dir.open_child_dir_readonly(SEGMENTS_DIR_NAME) {
                    if let Ok(seg_names) = seg_dir.list_names() {
                        for seg_name in seg_names {
                            let Ok(sst) = seg_dir.stat_nofollow(&seg_name) else {
                                continue;
                            };
                            if (sst.st_mode & libc::S_IFMT) == libc::S_IFREG {
                                if seg_name.ends_with(".jsonl") {
                                    fp.segment_files += 1;
                                }
                                if sst.st_size > 0 {
                                    fp.bytes = fp.bytes.saturating_add(sst.st_size as u64);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    fp
}

/// Returns `true` when `<state_dir>/history/` contains at least one non-empty segment.
pub fn has_stored_history(state_dir: &Path) -> bool {
    let Ok(Some(dir)) = AnchoredDir::open_readonly(&history_dir(state_dir)) else {
        return false;
    };
    let Ok(meta) = load_meta_readonly(&dir) else {
        return false;
    };
    meta.segments.iter().any(|s| s.entries > 0)
}

/// Reads segment inventory and opens segment files read-only for query scanning.
pub(crate) struct ReadOnlyHistoryAccess {
    pub meta: HistoryMeta,
    pub config: HistoryConfig,
    pub seg_dir: Option<AnchoredDir>,
}

pub(crate) fn open_readonly_access(state_dir: &Path) -> Result<Option<ReadOnlyHistoryAccess>> {
    let Some(dir) = AnchoredDir::open_readonly(&history_dir(state_dir))? else {
        return Ok(None);
    };
    let meta = load_meta_readonly(&dir)?;
    let config = read_config_from_dir(&dir)?.unwrap_or_default();
    let seg_dir = dir.open_child_dir_readonly(SEGMENTS_DIR_NAME)?;
    Ok(Some(ReadOnlyHistoryAccess {
        meta,
        config,
        seg_dir,
    }))
}

/// Reads all valid known records from one segment file (skipping malformed and future lines).
pub(crate) fn read_segment_records(
    seg_dir: &AnchoredDir,
    seg_name: &str,
) -> Result<(Vec<HistoryRecord>, usize, usize)> {
    let Some(file) = seg_dir.open_file_read(seg_name)? else {
        return Ok((Vec::new(), 0, 0));
    };
    let mut records = Vec::new();
    let mut malformed = 0usize;
    let mut future = 0usize;
    scan_jsonl_lines::<io::Error, _>(file, |raw| {
        if raw.trim_ascii().is_empty() {
            return Ok(true);
        }
        match parse_segment_line(raw) {
            ParsedSegmentLine::Known(rec) => records.push(*rec),
            ParsedSegmentLine::UnsupportedFutureVersion(_) => future += 1,
            ParsedSegmentLine::Malformed => malformed += 1,
        }
        Ok(true)
    })?;
    Ok((records, malformed, future))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::model::{
        AcquisitionCustody, DeliveryStatus, FetchObservation, SearchObservation,
        SearchResultReceipt,
    };
    use crate::history::redact::{build_fetch_record, build_search_record, RecordBuildContext};
    use crate::surface::CallerSurface;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_state(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/pleb-t-{}-hist-{tag}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        dir
    }

    fn prepare_test_state(state_dir: &Path) -> (u64, [u8; MAX_KEY_BYTES], HistoryConfig) {
        let dir = AnchoredDir::open_or_create(&history_dir(state_dir)).unwrap();
        let _lock = acquire_history_lock_blocking(&dir).unwrap();
        let cfg = read_config_from_dir(&dir).unwrap().unwrap_or_default();
        let (meta, _) = load_meta_for_write(&dir, false).unwrap();
        let key = load_or_create_hmac_key_locked(&dir).unwrap();
        (meta.generation, key, cfg)
    }

    #[test]
    fn default_off_creates_no_history_directory() {
        let state = temp_state("off");
        let cfg = resolve_history_config_with_env(&state, None, None);
        assert_eq!(cfg.mode, HistoryMode::Off);
        assert_eq!(cfg.source, HistoryConfigSource::Default);
        assert!(!history_dir(&state).exists());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn corrupt_config_and_invalid_env_fail_closed_to_off() {
        let state = temp_state("failclosed");
        // Invalid env value fails closed even if persisted config is Metadata.
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let bad_env = resolve_history_config_with_env(&state, Some("typo-off"), None);
        assert_eq!(bad_env.mode, HistoryMode::Off);
        assert_eq!(bad_env.source, HistoryConfigSource::FailClosed);
        assert!(bad_env.warning.is_some());

        // Corrupt config.json fails closed even if env requests Metadata.
        std::fs::write(history_config_path(&state), b"{not-json").unwrap();
        let corrupt = resolve_history_config_with_env(&state, Some("metadata"), None);
        assert_eq!(corrupt.mode, HistoryMode::Off);
        assert_eq!(corrupt.source, HistoryConfigSource::FailClosed);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn generation_counter_rejects_in_flight_append_after_clear() {
        let state = temp_state("gen");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen_before, key, cfg) = prepare_test_state(&state);
        let ctx = RecordBuildContext {
            ts_ms: now_epoch_ms(),
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://example.org/a".into(),
                final_url: Some("https://example.org/a".into()),
                ok: true,
                delivery: DeliveryStatus::Returned,
                custody: AcquisitionCustody::default(),
                ..Default::default()
            },
        )
        .unwrap();

        let cleared = clear_history(&state, false).unwrap();
        assert!(cleared.generation > gen_before);
        // Stale pre-clear record must be rejected!
        let committed = append_record_blocking(&state, &rec, gen_before, &cfg).unwrap();
        assert!(!committed);
        assert!(!has_stored_history(&state));
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn trailing_newline_repair_and_future_version_preservation() {
        let state = temp_state("repair");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let now = now_epoch_ms();
        let ctx = RecordBuildContext {
            ts_ms: now,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let r1 = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://keep.example.org/1".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &r1, gen, &cfg).unwrap());

        // Inject a future-version line AND a crashed partial line without trailing newline.
        let access = open_readonly_access(&state).unwrap().unwrap();
        let seg_name = access.meta.segments[0].name.clone();
        let seg_path = history_dir(&state).join(SEGMENTS_DIR_NAME).join(&seg_name);
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&seg_path)
                .unwrap();
            f.write_all(b"{\"v\":99,\"id\":\"future_1\",\"future_field\":true}\n{\"v\":1,\"broken")
                .unwrap();
        }

        // Next append must repair trailing newline so r2 parses cleanly!
        let r2 = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://drop.example.org/2".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &r2, gen, &cfg).unwrap());

        // Delete drop.example.org — must preserve both r1 AND the v:99 line byte-for-byte!
        let del = delete_by_domain(&state, "drop.example.org").unwrap();
        assert_eq!(del.removed_records, 1);
        assert_eq!(del.preserved_future_records, 1);
        let raw_after = std::fs::read_to_string(&seg_path).unwrap();
        assert!(raw_after.contains("\"v\":99,\"id\":\"future_1\",\"future_field\":true"));
        assert!(raw_after.contains("keep.example.org"));
        assert!(!raw_after.contains("drop.example.org"));
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn delete_by_domain_scrubs_mixed_search_results() {
        let state = temp_state("mixed");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let ctx = RecordBuildContext {
            ts_ms: now_epoch_ms(),
            surface: CallerSurface::Mcp,
            client: Some("codex"),
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let rec = build_search_record(
            &ctx,
            &SearchObservation {
                query: "rust async".into(),
                requested_provider: "auto".into(),
                provider: Some("exa".into()),
                ok: true,
                total_results: 2,
                results: vec![
                    SearchResultReceipt {
                        rank: 1,
                        url: "https://docs.rs/tokio".into(),
                        query_redacted: false,
                        title: "Tokio".into(),
                        published_date: None,
                        snippet: None,
                        extra_snippet_count: 0,
                        alternate_urls: vec![],
                    },
                    SearchResultReceipt {
                        rank: 2,
                        url: "https://secret.corp.example/doc".into(),
                        query_redacted: false,
                        title: "Internal".into(),
                        published_date: None,
                        snippet: None,
                        extra_snippet_count: 0,
                        alternate_urls: vec![],
                    },
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &rec, gen, &cfg).unwrap());

        let del = delete_by_domain(&state, "corp.example").unwrap();
        assert_eq!(del.removed_records, 0);
        assert_eq!(del.updated_records, 1);
        assert_eq!(del.removed_nested_items, 1);

        let access = open_readonly_access(&state).unwrap().unwrap();
        let (recs, _, _) = read_segment_records(
            access.seg_dir.as_ref().unwrap(),
            &access.meta.segments[0].name,
        )
        .unwrap();
        assert_eq!(recs.len(), 1);
        let super::super::model::HistoryPayload::Search(s) = &recs[0].payload else {
            panic!("expected search");
        };
        assert_eq!(s.results.len(), 1);
        assert_eq!(s.results[0].url, "https://docs.rs/tokio");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn concurrent_multithread_rich_appends_never_interleave() {
        let state = temp_state("concurrent");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Rich),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);

        let threads: Vec<_> = (0..6)
            .map(|t| {
                let state = state.clone();
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        let ctx = RecordBuildContext {
                            ts_ms: now_epoch_ms(),
                            surface: CallerSurface::Mcp,
                            client: Some("swarm-worker"),
                            tag: Some("stress"),
                            mode: HistoryMode::Rich,
                            config: &cfg,
                            hmac_key: &key,
                        };
                        let rec = build_fetch_record(
                            &ctx,
                            &FetchObservation {
                                request_url: format!("https://example.org/t{t}/p{i}"),
                                final_url: Some(format!("https://example.org/t{t}/p{i}")),
                                ok: true,
                                title: Some("A".repeat(200)),
                                headings: (0..20)
                                    .map(|h| format!("Heading {t}-{i}-{h} {}", "x".repeat(80)))
                                    .collect(),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        assert!(append_record_blocking(&state, &rec, gen, &cfg).unwrap());
                    }
                })
            })
            .collect();
        for th in threads {
            th.join().unwrap();
        }

        let access = open_readonly_access(&state).unwrap().unwrap();
        let mut total = 0usize;
        let mut bad = 0usize;
        for seg in &access.meta.segments {
            let (recs, malformed, _) =
                read_segment_records(access.seg_dir.as_ref().unwrap(), &seg.name).unwrap();
            total += recs.len();
            bad += malformed;
        }
        assert_eq!(bad, 0);
        assert_eq!(total, 120);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn corrupt_or_missing_meta_adopts_segments_and_refuses_future_meta_version() {
        let state = temp_state("meta-adopt");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let ctx = RecordBuildContext {
            ts_ms: now_epoch_ms(),
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://adopt.example.org/secret".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &rec, gen, &cfg).unwrap());

        let meta_path = history_dir(&state).join(META_FILE_NAME);
        // 1. Corrupt meta.json: delete_by_domain must still adopt segment and purge it!
        std::fs::write(&meta_path, b"{\"schema_version\":1,\"generation\":7,BROKEN").unwrap();
        let del = delete_by_domain(&state, "adopt.example.org").unwrap();
        assert_eq!(del.removed_records, 1);
        assert!(!has_stored_history(&state));
        let dir = AnchoredDir::open_readonly(&history_dir(&state))
            .unwrap()
            .unwrap();
        let rebuilt = load_meta_readonly(&dir).unwrap();
        assert!(rebuilt.generation > 7);

        // 2. Missing meta.json: clear_history must adopt orphan segment and remove it!
        assert!(append_record_blocking(&state, &rec, rebuilt.generation, &cfg).unwrap());
        std::fs::remove_file(&meta_path).unwrap();
        let cleared = clear_history(&state, false).unwrap();
        assert_eq!(cleared.cleared_segments, 1);
        assert!(!has_stored_history(&state));

        // 3. Future meta.schema_version: refuse to overwrite or delete!
        let future_meta = br#"{"schema_version":99,"generation":42,"segments":[]}"#;
        std::fs::write(&meta_path, future_meta).unwrap();
        assert!(clear_history(&state, false).is_err());
        assert!(delete_by_domain(&state, "adopt.example.org").is_err());
        assert_eq!(std::fs::read(&meta_path).unwrap(), future_meta);
        let eff = resolve_history_config_with_env(&state, None, None);
        assert_eq!(eff.mode, HistoryMode::Off);
        assert_eq!(eff.source, HistoryConfigSource::FailClosed);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn meta_loss_and_corruption_heal_on_write_and_clear_still_rejects_stale_tickets() {
        let state = temp_state("meta-heal");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let build_rec = |url: &str| {
            let ctx = RecordBuildContext {
                ts_ms: now_epoch_ms(),
                surface: CallerSurface::Cli,
                client: None,
                tag: None,
                mode: HistoryMode::Metadata,
                config: &cfg,
                hmac_key: &key,
            };
            build_fetch_record(
                &ctx,
                &FetchObservation {
                    request_url: url.into(),
                    ok: true,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        assert!(
            append_record_blocking(&state, &build_rec("https://one.example.org"), gen, &cfg)
                .unwrap()
        );

        let meta_path = history_dir(&state).join(META_FILE_NAME);

        // 1. Remove meta.json, capture pre-acquisition ticket, record via production path.
        std::fs::remove_file(&meta_path).unwrap();
        let ticket_after_loss = capture_history_ticket(&state);
        assert!(ticket_after_loss.is_enabled());
        let recorder = super::super::HistoryRecorder::from_ticket(
            &state,
            CallerSurface::Cli,
            None,
            ticket_after_loss.clone(),
        );
        assert!(recorder
            .record_fetch(&FetchObservation {
                request_url: "https://two.example.org".into(),
                ok: true,
                ..Default::default()
            })
            .is_some());
        // meta.json must be healed on disk and parse cleanly.
        let healed_bytes = std::fs::read(&meta_path).unwrap();
        let healed: HistoryMeta = serde_json::from_slice(&healed_bytes).unwrap();
        assert_eq!(
            healed.generation,
            ticket_after_loss.expected_generation.unwrap()
        );
        assert_eq!(healed.segments.iter().map(|s| s.entries).sum::<u64>(), 2);

        // 2. Corrupt meta.json, capture ticket, record via production path.
        std::fs::write(&meta_path, b"{\"schema_version\":1,\"generation\":5,BROKEN").unwrap();
        let ticket_after_corrupt = capture_history_ticket(&state);
        assert!(ticket_after_corrupt.is_enabled());
        assert_eq!(ticket_after_corrupt.expected_generation, Some(6));
        let recorder2 = super::super::HistoryRecorder::from_ticket(
            &state,
            CallerSurface::Cli,
            None,
            ticket_after_corrupt.clone(),
        );
        assert!(recorder2
            .record_fetch(&FetchObservation {
                request_url: "https://three.example.org".into(),
                ok: true,
                ..Default::default()
            })
            .is_some());
        let healed2: HistoryMeta =
            serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        assert_eq!(healed2.generation, 6);

        // 3. Concurrent `history clear` must still reject a stale pre-clear ticket.
        let pre_clear_ticket = capture_history_ticket(&state);
        assert!(pre_clear_ticket.is_enabled());
        let cleared = clear_history(&state, false).unwrap();
        assert!(cleared.generation > pre_clear_ticket.expected_generation.unwrap());
        let stale_recorder = super::super::HistoryRecorder::from_ticket(
            &state,
            CallerSurface::Cli,
            None,
            pre_clear_ticket,
        );
        assert!(stale_recorder
            .record_fetch(&FetchObservation {
                request_url: "https://stale.example.org".into(),
                ok: true,
                ..Default::default()
            })
            .is_none());
        assert!(!has_stored_history(&state));

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn invalid_exclude_domains_in_config_fails_closed() {
        let state = temp_state("bad-exclude");
        crate::fs_private::ensure_private_dir(&history_dir(&state)).unwrap();
        let cfg_path = history_config_path(&state);
        std::fs::write(
            &cfg_path,
            br#"{"schema_version":1,"mode":"metadata","exclude_domains":["not a valid host"]}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600));
        }
        let eff = resolve_history_config_with_env(&state, Some("metadata"), None);
        assert_eq!(eff.mode, HistoryMode::Off);
        assert_eq!(eff.source, HistoryConfigSource::FailClosed);
        assert!(eff.warning.unwrap().contains("exclude_domains"));
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn queued_writers_share_one_deadline_when_another_process_holds_the_lock() {
        let state = temp_state("queued-deadline");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        // A separate open file conflicts under flock just as another process would.
        let dir = AnchoredDir::open_or_create(&history_dir(&state)).unwrap();
        let held = acquire_history_lock_blocking(&dir).unwrap();

        const WRITERS: u32 = 8;
        let started = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..WRITERS {
                scope.spawn(|| {
                    let attempt = record_with_lock(&state, None, |_, _, _| None);
                    assert!(matches!(attempt, RecordAttempt::Dropped));
                });
            }
        });
        let elapsed = started.elapsed();
        assert!(elapsed >= HOT_APPEND_MAX_WAIT, "gave up early: {elapsed:?}");
        assert!(
            elapsed < HOT_APPEND_MAX_WAIT * WRITERS / 2,
            "writers waited in turn: {elapsed:?}"
        );

        drop(held);
        let attempt = record_with_lock(&state, None, |_, _, _| None);
        assert!(matches!(attempt, RecordAttempt::Skipped));
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn concurrent_hot_path_appends_do_not_drop_records() {
        let state = temp_state("concurrent-mcp");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let ticket = capture_history_ticket(&state);
        assert!(ticket.is_enabled());

        const THREADS: usize = 8;
        const PER_THREAD: usize = 6;
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for t in 0..THREADS {
            let state_cl = state.clone();
            let ticket_cl = ticket.clone();
            let barrier_cl = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier_cl.wait();
                let mut ok_count = 0usize;
                for i in 0..PER_THREAD {
                    let rec = super::super::HistoryRecorder::from_ticket(
                        &state_cl,
                        CallerSurface::Mcp,
                        Some("claude-code".into()),
                        ticket_cl.clone(),
                    );
                    if rec
                        .record_fetch(&FetchObservation {
                            request_url: format!("https://parallel-{t}.example.org/p/{i}"),
                            ok: true,
                            ..Default::default()
                        })
                        .is_some()
                    {
                        ok_count += 1;
                    }
                }
                ok_count
            }));
        }

        let total_ok: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total_ok, THREADS * PER_THREAD);
        let dir = AnchoredDir::open_readonly(&history_dir(&state))
            .unwrap()
            .unwrap();
        let meta = load_meta_readonly(&dir).unwrap();
        assert_eq!(meta.dropped_records, 0);
        assert_eq!(
            meta.segments.iter().map(|s| s.entries).sum::<u64>(),
            (THREADS * PER_THREAD) as u64
        );
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn reusable_jsonl_scanner_preserves_future_version_bytes_verbatim_across_crlf_and_eof() {
        let state = temp_state("future-verbatim");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let now = now_epoch_ms();
        let ctx = RecordBuildContext {
            ts_ms: now,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let keep_rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://keep.example.org/a".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        let drop_rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://drop.example.org/b".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &keep_rec, gen, &cfg).unwrap());
        assert!(append_record_blocking(&state, &drop_rec, gen, &cfg).unwrap());

        let access = open_readonly_access(&state).unwrap().unwrap();
        let seg_name = access.meta.segments[0].name.clone();
        let seg_path = history_dir(&state).join(SEGMENTS_DIR_NAME).join(&seg_name);
        let future_crlf = br#"{"v": 99,  "id":"f1", "z":1, "a":2}"#;
        let future_eof = br#"{"v":100,"id":"f2","nested":{"k": [1, 2]}}"#;
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&seg_path)
                .unwrap();
            f.write_all(future_crlf).unwrap();
            f.write_all(b"\r\n\n").unwrap();
            f.write_all(future_eof).unwrap();
        }

        let seg_dir = access.seg_dir.as_ref().unwrap();
        let (recs, malformed, future_count) = read_segment_records(seg_dir, &seg_name).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(malformed, 0);
        assert_eq!(future_count, 2);

        let del = delete_by_domain(&state, "drop.example.org").unwrap();
        assert_eq!(del.removed_records, 1);
        assert_eq!(del.preserved_future_records, 2);
        let raw_after = std::fs::read(&seg_path).unwrap();
        let mut expected_f1 = future_crlf.to_vec();
        expected_f1.extend_from_slice(b"\r\n");
        assert!(raw_after
            .windows(expected_f1.len())
            .any(|w| w == expected_f1.as_slice()));
        assert!(raw_after.ends_with(future_eof));
        assert!(!raw_after
            .windows(b"drop.example.org".len())
            .any(|w| w == b"drop.example.org"));

        let summary = summarize_segment(seg_dir, &seg_name).unwrap();
        assert_eq!(summary.entries, 3);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn rewrite_and_trim_preserve_future_version_whitespace_and_line_endings_byte_for_byte() {
        let state = temp_state("future-ws-bytes");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let now = now_epoch_ms();
        let ctx = RecordBuildContext {
            ts_ms: now,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let keep_rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://keep.example.org/ws".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        let drop_rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: "https://drop.example.org/ws".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &drop_rec, gen, &cfg).unwrap());
        assert!(append_record_blocking(&state, &keep_rec, gen, &cfg).unwrap());

        let access = open_readonly_access(&state).unwrap().unwrap();
        let seg_name = access.meta.segments[0].name.clone();
        let seg_path = history_dir(&state).join(SEGMENTS_DIR_NAME).join(&seg_name);
        let future_ws_crlf = b"  \t{\"v\": 99, \"id\":\"ws1\", \"raw\": \"x\"}  \t\r\n";
        let future_ws_eof = b"  {\"v\":100,\"id\":\"ws2\"}  ";
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&seg_path)
                .unwrap();
            f.write_all(future_ws_crlf).unwrap();
            f.write_all(future_ws_eof).unwrap();
        }

        let del = delete_by_domain(&state, "drop.example.org").unwrap();
        assert_eq!(del.removed_records, 1);
        assert_eq!(del.preserved_future_records, 2);
        let after_rewrite = std::fs::read(&seg_path).unwrap();
        assert!(after_rewrite
            .windows(future_ws_crlf.len())
            .any(|w| w == future_ws_crlf.as_slice()));
        assert!(after_rewrite.ends_with(future_ws_eof));

        let access = open_readonly_access(&state).unwrap().unwrap();
        let seg_dir = access.seg_dir.as_ref().unwrap();
        let mut meta = access.meta;
        let trimmed = enforce_retention_and_cap_locked(
            seg_dir,
            &mut meta,
            0,
            (future_ws_crlf.len() + future_ws_eof.len()) as u64,
        )
        .unwrap();
        assert_eq!(trimmed.removed_records, 1);
        assert_eq!(trimmed.preserved_future_records, 2);
        assert_eq!(meta.segments[0].entries, 2);
        let after_trim = std::fs::read(&seg_path).unwrap();
        let mut expected_trimmed = future_ws_crlf.to_vec();
        expected_trimmed.extend_from_slice(future_ws_eof);
        assert_eq!(after_trim, expected_trimmed);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn interrupted_append_stale_segment_index_recovers_for_list_and_show() {
        let state = temp_state("stale-index");
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();
        let (gen, key, cfg) = prepare_test_state(&state);
        let base_ts = now_epoch_ms().saturating_sub(60_000);
        let ctx1 = RecordBuildContext {
            ts_ms: base_ts,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &key,
        };
        let r1 = build_fetch_record(
            &ctx1,
            &FetchObservation {
                request_url: "https://example.org/first".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(append_record_blocking(&state, &r1, gen, &cfg).unwrap());

        // Simulate an append that flushed bytes to the active listed segment and crashed before
        // committing updated `max_ts_ms`, `bytes`, and `entries` into `meta.json`.
        let r2_ts = base_ts + 30_000;
        let ctx2 = RecordBuildContext {
            ts_ms: r2_ts,
            ..ctx1
        };
        let r2 = build_fetch_record(
            &ctx2,
            &FetchObservation {
                request_url: "https://example.org/second".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        let access = open_readonly_access(&state).unwrap().unwrap();
        let seg_name = access.meta.segments[0].name.clone();
        let seg_path = history_dir(&state).join(SEGMENTS_DIR_NAME).join(&seg_name);
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&seg_path)
                .unwrap();
            let mut line = serde_json::to_vec(&r2).unwrap();
            line.push(b'\n');
            f.write_all(&line).unwrap();
        }

        let listed = super::super::query::list_history_at(
            &state,
            &super::super::query::HistoryQueryFilter::default(),
            r2_ts + 1_000,
        )
        .unwrap();
        assert_eq!(listed.records.len(), 2);
        assert!(listed.records.iter().any(|r| r.id == r2.id));

        let shown = super::super::query::show_history_at(&state, &r2.id, r2_ts + 1_000)
            .unwrap()
            .expect("indexed exact-ID lookup must recover stale segment bounds");
        assert_eq!(shown.record.id, r2.id);

        let _ = std::fs::remove_dir_all(&state);
    }

    fn receipt(ts_ms: u64, key: &[u8; 32], url: &str) -> HistoryRecord {
        build_fetch_record(
            &RecordBuildContext {
                ts_ms,
                surface: CallerSurface::Cli,
                client: None,
                tag: None,
                mode: HistoryMode::Metadata,
                config: &HistoryConfig::default(),
                hmac_key: key,
            },
            &FetchObservation {
                request_url: url.into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn implicit_prune_requires_a_readable_policy_under_lock() {
        let state = temp_state("retention");
        let now = now_epoch_ms();
        let (generation, key, mut cfg) = prepare_test_state(&state);
        cfg.retention_days = 365;
        update_history_config(
            &state,
            HistoryConfigUpdate {
                retention_days: Some(cfg.retention_days),
                ..Default::default()
            },
        )
        .unwrap();
        let old = receipt(now - 100 * 86_400_000, &key, "https://example.org/old");
        append_record_blocking(&state, &old, generation, &cfg).unwrap();
        assert_eq!(prune_history(&state, None, now).unwrap().removed_records, 0);
        let dir = AnchoredDir::open_readonly(&history_dir(&state))
            .unwrap()
            .unwrap();
        let lock = acquire_history_lock_blocking(&dir).unwrap();
        let other = state.clone();
        let pruning = std::thread::spawn(move || prune_history(&other, None, now));
        dir.write_file_atomic(CONFIG_FILE_NAME, b"{broken", true)
            .unwrap();
        drop(lock);
        assert!(pruning.join().unwrap().is_err());
        assert!(has_stored_history(&state));
        for bad in [
            br#"{"schema_version":8}"#.as_slice(),
            br#"{"schema_version":1,"retention_days":0}"#,
        ] {
            dir.write_file_atomic(CONFIG_FILE_NAME, bad, true).unwrap();
            assert!(prune_history(&state, None, now).is_err());
            assert!(has_stored_history(&state));
        }
        assert_eq!(
            prune_history_before(&state, now).unwrap().removed_records,
            1
        );
        append_record_blocking(&state, &old, generation, &cfg).unwrap();
        dir.unlink(CONFIG_FILE_NAME).unwrap();
        assert_eq!(prune_history(&state, None, now).unwrap().removed_records, 1);
        std::fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn partial_summary_never_publishes_full_length_and_unknown_data_survives() {
        let state = temp_state("scan-failure");
        let now = now_epoch_ms();
        let (generation, key, cfg) = prepare_test_state(&state);
        let first = receipt(now - 1_000, &key, "https://example.org/first");
        let last = receipt(now, &key, "https://example.org/last");
        append_record_blocking(&state, &first, generation, &cfg).unwrap();
        let dir = history_dir(&state);
        let meta_file = dir.join(META_FILE_NAME);
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta_file).unwrap()).unwrap();
        old["extra"] = serde_json::json!({"future":true});
        old["segments"][0]["extra"] = serde_json::json!(123);
        let raw_meta = serde_json::to_vec(&old).unwrap();
        std::fs::write(&meta_file, &raw_meta).unwrap();
        let path = dir
            .join(SEGMENTS_DIR_NAME)
            .join(old["segments"][0]["name"].as_str().unwrap());
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{}", serde_json::to_string(&last).unwrap()).unwrap();
        FAIL_SUMMARY_AFTER.set(Some(1));
        assert!(prune_history_before(&state, 0).is_err());
        assert_eq!(std::fs::read(&meta_file).unwrap(), raw_meta);
        for _ in 0..2 {
            prune_history_before(&state, 0).unwrap();
            let found = crate::history::show_history(&state, &last.id)
                .unwrap()
                .unwrap();
            assert_eq!(found.record, last);
            let meta: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&meta_file).unwrap()).unwrap();
            assert_eq!(meta["extra"], old["extra"]);
            assert_eq!(meta["segments"][0]["extra"], old["segments"][0]["extra"]);
        }
        std::fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn mixed_segments_keep_opaque_bytes_and_reclaim_known_records_first() {
        let state = temp_state("mixed");
        let now = now_epoch_ms();
        let (_, key, _) = prepare_test_state(&state);
        update_history_config(
            &state,
            HistoryConfigUpdate {
                max_total_bytes: Some(MIN_MAX_TOTAL_BYTES),
                ..Default::default()
            },
        )
        .unwrap();
        let dir = AnchoredDir::open_readonly(&history_dir(&state))
            .unwrap()
            .unwrap();
        let seg_dir = dir.open_or_create_child_dir(SEGMENTS_DIR_NAME).unwrap();
        let mut opaque = format!(
            "  {{\"v\":4294967296,\"unknown\":\"{}\"}}  \r\n",
            "x".repeat(530_000)
        );
        opaque.push_str("{\"v\":18446744073709551617,\"payload\":{}}\n");
        for i in 0..3 {
            let mut suspect = receipt(now, &key, "https://example.org/suspect");
            match i {
                0 => suspect.id = crate::history::mint_history_id(now + 1),
                1 => suspect.ts += 1,
                _ => suspect.op = crate::history::HistoryOp::Map,
            }
            let raw = serde_json::to_string(&suspect).unwrap();
            assert!(matches!(
                parse_segment_line(raw.as_bytes()),
                ParsedSegmentLine::Malformed
            ));
            opaque.push_str(&raw);
            opaque.push('\n');
        }
        let valid = receipt(now, &key, "https://example.org/known");
        let input = format!("{opaque}{}\n", serde_json::to_string(&valid).unwrap());
        for index in 1..=2 {
            let name = format!("seg_{}_{index:06}.jsonl", encode_ts_ms_base36(now));
            seg_dir
                .write_file_atomic(&name, input.as_bytes(), true)
                .unwrap();
        }
        let mut meta = load_meta_readonly(&dir).unwrap();
        let outcome =
            enforce_retention_and_cap_locked(&seg_dir, &mut meta, 0, MIN_MAX_TOTAL_BYTES).unwrap();
        assert_eq!(outcome.removed_records, 2);
        assert_eq!(outcome.preserved_future_records, 4);
        for seg in &meta.segments {
            assert_eq!(
                seg_dir
                    .read_file_optional(&seg.name, MIN_MAX_TOTAL_BYTES)
                    .unwrap()
                    .unwrap(),
                opaque.as_bytes()
            );
        }
        assert!(resolve_history_config_with_env(&state, None, None)
            .warning
            .unwrap()
            .contains("byte cap"));
        std::fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn exact_query_identity_and_config_reader_limit_are_enforced() {
        use crate::history::redact::{
            compute_url_hmac, sanitize_url, verify_promotion_target, MAX_URL_BYTES,
        };
        let state = temp_state("identity");
        let (_, key, _) = prepare_test_state(&state);
        let base = "https://example.org/?download&q=a%20b&v=a+b&extra=";
        let exact = format!("{base}{}", "x".repeat(MAX_URL_BYTES - base.len()));
        assert_eq!(sanitize_url(&exact).unwrap().display, exact);
        let digest = compute_url_hmac(&key, &exact).unwrap();
        verify_promotion_target(&state, &exact, Some(&digest)).unwrap();
        assert!(
            verify_promotion_target(&state, &exact.replace("%20", "+"), Some(&digest)).is_err()
        );
        let redacted = sanitize_url(&format!("{base}&token=SECRET")).unwrap();
        assert!(redacted.display.starts_with(base));
        assert!(!redacted.display.contains("SECRET"));
        assert!(redacted.query_redacted);
        update_history_config(&state, HistoryConfigUpdate::default()).unwrap();
        let config_path = history_config_path(&state);
        let prior = std::fs::read(&config_path).unwrap();
        let huge = (0..4_500)
            .map(|n| format!("{}-{n}.example.org", "x".repeat(50)))
            .collect();
        let err = update_history_config(
            &state,
            HistoryConfigUpdate {
                add_exclude_domains: huge,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.is::<crate::history::InvalidHistoryInput>());
        assert_eq!(std::fs::read(&config_path).unwrap(), prior);
        std::fs::remove_dir_all(state).unwrap();
    }
}
