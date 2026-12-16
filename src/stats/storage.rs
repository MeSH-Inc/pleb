//! Lock-coordinated append-only journal and monthly rollup storage under `<state_dir>/stats/`.

use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::context::{
    acquire_private_lock, acquire_private_lock_shared, cleanup_abandoned_atomic_temps,
    ensure_private_dir, remove_private_state_entry, try_acquire_private_lock,
    write_private_file_atomic,
};
use crate::search::state::{civil_from_days, days_from_civil};

use super::model::{DailyBucket, JournalLine, MonthlyLedger, StatsEvent, LEDGER_SCHEMA_VERSION};

pub(crate) const STATS_DIR_NAME: &str = "stats";
const LOCK_FILE_NAME: &str = "stats.lock";
const JOURNAL_FILE_NAME: &str = "journal.jsonl";
/// Compact the append journal once it reaches 64 KiB (~300–500 events).
const COMPACT_THRESHOLD_BYTES: u64 = 64 * 1024;
/// Bound recursion depth when walking `<state_dir>` for storage footprint.
const MAX_STORAGE_WALK_DEPTH: usize = 8;

pub(crate) fn stats_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(STATS_DIR_NAME)
}

pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn utc_day_number(epoch_secs: u64) -> i64 {
    (epoch_secs / 86_400) as i64
}

pub(crate) fn format_utc_date(day_num: i64) -> String {
    let (year, month, day) = civil_from_days(day_num);
    format!("{year:04}-{month:02}-{day:02}")
}

pub(crate) fn format_utc_month(year: i64, month: u32) -> String {
    format!("{year:04}-{month:02}")
}

pub(crate) fn utc_date_and_month(epoch_secs: u64) -> (String, String) {
    let (year, month, day) = civil_from_days(utc_day_number(epoch_secs));
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{year:04}-{month:02}"),
    )
}

/// Validates and parses `YYYY-MM` into `(year, month)`.
pub(crate) fn parse_month_key(raw: &str) -> Option<(i64, u32)> {
    let trimmed = raw.trim();
    if trimmed.len() != 7 || trimmed.as_bytes()[4] != b'-' {
        return None;
    }
    let year: i64 = trimmed[..4].parse().ok()?;
    let month: u32 = trimmed[5..7].parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    Some((year, month))
}

/// Validates and parses `YYYY-MM-DD` into Unix day number.
pub(crate) fn parse_date_key(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.len() != 10 || trimmed.as_bytes()[4] != b'-' || trimmed.as_bytes()[7] != b'-' {
        return None;
    }
    let year: i64 = trimmed[..4].parse().ok()?;
    let month: u32 = trimmed[5..7].parse().ok()?;
    let day: u32 = trimmed[8..10].parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let day_num = days_from_civil(year, month, day);
    if civil_from_days(day_num) != (year, month, day) {
        return None;
    }
    Some(day_num)
}

/// Last calendar day (Unix day number) of `(year, month)`.
pub(crate) fn last_day_of_month(year: i64, month: u32) -> i64 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    days_from_civil(next_year, next_month, 1) - 1
}

/// Enumerates all `YYYY-MM` keys overlapping `[start_day, end_day]`.
pub(crate) fn months_in_range(start_day: i64, end_day: i64) -> Vec<String> {
    if start_day > end_day {
        return Vec::new();
    }
    let (mut y, mut m, _) = civil_from_days(start_day);
    let (end_y, end_m, _) = civil_from_days(end_day);
    let mut out = Vec::new();
    while (y, m) <= (end_y, end_m) {
        out.push(format_utc_month(y, m));
        if m == 12 {
            y += 1;
            m = 1;
        } else {
            m += 1;
        }
    }
    out
}

fn open_private_append(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata()?;
        let current_uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != current_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to write stats journal {}", path.display()),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(file)
}

fn open_private_read(path: &Path) -> std::io::Result<Option<File>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        let current_uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != current_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to read stats file {}", path.display()),
            ));
        }
    }
    Ok(Some(file))
}

/// Appends one event at `epoch_secs` under a shared lock (`LOCK_SH`).
/// Triggers a non-blocking compaction if the journal exceeds `COMPACT_THRESHOLD_BYTES`.
pub(crate) fn append_event_at(state_dir: &Path, event: StatsEvent, epoch_secs: u64) -> Result<()> {
    let dir = stats_dir(state_dir);
    ensure_private_dir(state_dir)?;
    ensure_private_dir(&dir)?;

    let mut payload = serde_json::to_vec(&JournalLine {
        ts: epoch_secs,
        e: event,
    })?;
    payload.push(b'\n');

    let lock_path = dir.join(LOCK_FILE_NAME);
    let journal_path = dir.join(JOURNAL_FILE_NAME);
    let journal_len = {
        let _shared = acquire_private_lock_shared(&lock_path)?;
        let mut file = open_private_append(&journal_path)?;
        file.write_all(&payload)?;
        file.metadata().map(|m| m.len()).unwrap_or(0)
    };

    if journal_len >= COMPACT_THRESHOLD_BYTES {
        let _ = compact_nonblocking(&dir);
    }
    Ok(())
}

/// Non-blocking compaction attempted opportunistically by hot-path writers.
fn compact_nonblocking(dir: &Path) -> Result<bool> {
    let lock_path = dir.join(LOCK_FILE_NAME);
    let Some(_exclusive) = try_acquire_private_lock(&lock_path)? else {
        return Ok(false);
    };
    compact_under_exclusive_lock(dir)
}

/// Blocking compaction executed by `pleb stats` before reading rollups.
pub(crate) fn compact_blocking(state_dir: &Path) -> Result<bool> {
    let dir = stats_dir(state_dir);
    let journal_path = dir.join(JOURNAL_FILE_NAME);
    let meta = match std::fs::symlink_metadata(&journal_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || meta.len() == 0 {
        return Ok(false);
    }
    let _exclusive = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
    compact_under_exclusive_lock(&dir)
}

fn read_journal_entries(journal_path: &Path) -> Result<Vec<JournalLine>> {
    let Some(file) = open_private_read(journal_path)? else {
        return Ok(Vec::new());
    };
    let reader = BufReader::new(file);
    let mut lines = Vec::new();
    for raw in reader.lines() {
        let Ok(line) = raw else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<JournalLine>(trimmed) {
            Ok(parsed) => lines.push(parsed),
            Err(err) => {
                crate::log::warn!("skipping malformed stats journal line: {err}");
            }
        }
    }
    Ok(lines)
}

fn read_monthly_ledger(path: &Path, month: &str) -> MonthlyLedger {
    let file = match open_private_read(path) {
        Ok(Some(file)) => file,
        Ok(None) => return MonthlyLedger::new(month.to_string()),
        Err(err) => {
            crate::log::warn!("failed to read stats ledger {}: {err}", path.display());
            return MonthlyLedger::new(month.to_string());
        }
    };
    match serde_json::from_reader::<_, MonthlyLedger>(BufReader::new(file)) {
        Ok(ledger) if ledger.schema_version == LEDGER_SCHEMA_VERSION => ledger,
        Ok(ledger) => {
            crate::log::warn!(
                "ignoring stats ledger {} with unsupported schema_version {}",
                path.display(),
                ledger.schema_version
            );
            MonthlyLedger::new(month.to_string())
        }
        Err(err) => {
            crate::log::warn!(
                "stats ledger {} contains corrupted JSON: {err}",
                path.display()
            );
            MonthlyLedger::new(month.to_string())
        }
    }
}

fn compact_under_exclusive_lock(dir: &Path) -> Result<bool> {
    let journal_path = dir.join(JOURNAL_FILE_NAME);
    let entries = read_journal_entries(&journal_path)?;
    if entries.is_empty() {
        if journal_path.exists() {
            let _ = remove_private_state_entry(&journal_path);
        }
        return Ok(false);
    }

    let mut by_month: BTreeMap<String, Vec<(String, StatsEvent)>> = BTreeMap::new();
    for entry in entries {
        let (day_key, month_key) = utc_date_and_month(entry.ts);
        by_month
            .entry(month_key)
            .or_default()
            .push((day_key, entry.e));
    }

    for (month_key, month_events) in by_month {
        let path = dir.join(format!("{month_key}.json"));
        let mut ledger = read_monthly_ledger(&path, &month_key);
        for (day_key, event) in month_events {
            ledger.days.entry(day_key).or_default().apply(&event);
        }
        let encoded = serde_json::to_vec(&ledger)?;
        write_private_file_atomic(&path, &encoded)?;
        cleanup_abandoned_atomic_temps(&path);
    }

    remove_private_state_entry(&journal_path)?;
    Ok(true)
}

/// Discovers all valid `YYYY-MM` monthly rollup files in `<state_dir>/stats/`.
pub(crate) fn list_month_keys(state_dir: &Path) -> Vec<String> {
    let dir = stats_dir(state_dir);
    let Ok(read_dir) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut months = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(stem) = name_str.strip_suffix(".json") else {
            continue;
        };
        if parse_month_key(stem).is_some() {
            months.push(stem.to_string());
        }
    }
    months.sort();
    months
}

/// Loaded daily buckets plus earliest recorded UTC date across the ledger.
pub(crate) struct LoadedDays {
    pub days: BTreeMap<String, DailyBucket>,
    pub ledger_since: Option<String>,
}

/// Loads daily buckets overlapping `[start_day, end_day]` (or all days if `start_day` is `None`).
/// Compacts `journal.jsonl` when writable, falling back to read-only in-memory folding otherwise.
pub(crate) fn load_days(
    state_dir: &Path,
    start_day: Option<i64>,
    end_day: i64,
) -> Result<LoadedDays> {
    let dir = stats_dir(state_dir);
    if !dir.exists() {
        return Ok(LoadedDays {
            days: BTreeMap::new(),
            ledger_since: None,
        });
    }

    let mut pending_journal: Vec<JournalLine> = Vec::new();
    if let Err(err) = compact_blocking(state_dir) {
        crate::log::debug!("stats compaction skipped (falling back to read-only fold): {err}");
        if let Ok(lines) = read_journal_entries(&dir.join(JOURNAL_FILE_NAME)) {
            pending_journal = lines;
        }
    }

    // Hold a shared lock while reading monthly rollups if possible so readers observe
    // a consistent snapshot across months, but never fail on a read-only state_dir.
    let _shared_guard = acquire_private_lock_shared(&dir.join(LOCK_FILE_NAME)).ok();

    let all_months = list_month_keys(state_dir);
    let mut ledger_since: Option<String> = None;
    for month in &all_months {
        let ledger = read_monthly_ledger(&dir.join(format!("{month}.json")), month);
        if let Some((first, _)) = ledger.days.iter().find(|(_, b)| !b.is_empty()) {
            ledger_since = Some(first.clone());
            break;
        }
    }

    let target_months: Vec<String> = match start_day {
        Some(start) => {
            let wanted = months_in_range(start, end_day);
            wanted
                .into_iter()
                .filter(|m| all_months.binary_search(m).is_ok())
                .collect()
        }
        None => all_months,
    };

    let mut days: BTreeMap<String, DailyBucket> = BTreeMap::new();
    for month in target_months {
        let ledger = read_monthly_ledger(&dir.join(format!("{month}.json")), &month);
        for (day_key, bucket) in ledger.days {
            if bucket.is_empty() {
                continue;
            }
            let Some(day_num) = parse_date_key(&day_key) else {
                continue;
            };
            if let Some(start) = start_day {
                if day_num < start {
                    continue;
                }
            }
            if day_num > end_day {
                continue;
            }
            days.entry(day_key).or_default().merge(&bucket);
        }
    }

    for line in pending_journal {
        let day_num = utc_day_number(line.ts);
        let day_key = format_utc_date(day_num);
        match &ledger_since {
            None => ledger_since = Some(day_key.clone()),
            Some(existing) if day_key < *existing => ledger_since = Some(day_key.clone()),
            _ => {}
        }
        if let Some(start) = start_day {
            if day_num < start {
                continue;
            }
        }
        if day_num > end_day {
            continue;
        }
        days.entry(day_key).or_default().apply(&line.e);
    }

    Ok(LoadedDays { days, ledger_since })
}

/// Summary returned by `pleb stats reset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResetOutcome {
    pub cleared_all: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    pub months_removed: Vec<String>,
    pub journal_cleared: bool,
}

/// Validates a user-supplied `YYYY-MM` month argument, returning the normalized `YYYY-MM` key.
pub fn validate_month_arg(raw: &str) -> std::result::Result<String, String> {
    let Some((y, m)) = parse_month_key(raw) else {
        return Err(format!(
            "invalid month '{raw}'; expected YYYY-MM (e.g. 2026-11)"
        ));
    };
    Ok(format_utc_month(y, m))
}

/// Removes all ledger history (`before == None`) or prunes monthly files strictly before `YYYY-MM`.
pub fn reset_stats(state_dir: &Path, before: Option<&str>) -> Result<ResetOutcome> {
    let cutoff = match before {
        Some(raw) => Some(validate_month_arg(raw).map_err(|msg| anyhow::anyhow!(msg))?),
        None => None,
    };

    let dir = stats_dir(state_dir);
    if !dir.exists() {
        return Ok(ResetOutcome {
            cleared_all: cutoff.is_none(),
            before: cutoff,
            months_removed: Vec::new(),
            journal_cleared: false,
        });
    }

    ensure_private_dir(&dir)?;
    let _exclusive = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;

    match cutoff {
        None => {
            let months_removed = list_month_keys(state_dir);
            let journal_path = dir.join(JOURNAL_FILE_NAME);
            let journal_cleared = journal_path.exists();
            if journal_cleared {
                remove_private_state_entry(&journal_path)?;
            }
            for month in &months_removed {
                let path = dir.join(format!("{month}.json"));
                remove_private_state_entry(&path)?;
                cleanup_abandoned_atomic_temps(&path);
            }
            Ok(ResetOutcome {
                cleared_all: true,
                before: None,
                months_removed,
                journal_cleared,
            })
        }
        Some(before_month) => {
            // Compact first so any uncompacted journal entries older than `before_month`
            // are moved into their monthly file and pruned cleanly.
            let _ = compact_under_exclusive_lock(&dir)?;
            let mut months_removed = Vec::new();
            for month in list_month_keys(state_dir) {
                if month < before_month {
                    let path = dir.join(format!("{month}.json"));
                    remove_private_state_entry(&path)?;
                    cleanup_abandoned_atomic_temps(&path);
                    months_removed.push(month);
                }
            }
            Ok(ResetOutcome {
                cleared_all: false,
                before: Some(before_month),
                months_removed,
                journal_cleared: false,
            })
        }
    }
}

/// Point-in-time disk usage of `<state_dir>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StorageFootprint {
    pub page_cache_entries: usize,
    pub page_cache_bytes: u64,
    pub evidence_bytes: u64,
    pub artifacts_bytes: u64,
    pub cef_cache_bytes: u64,
    pub data_bytes: u64,
    pub stats_bytes: u64,
    pub stats_months: usize,
    pub other_bytes: u64,
    pub total_bytes: u64,
}

fn allocated_file_bytes(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Clamp logical length to physical 512-byte blocks so sparse Chromium cache files
        // report actual disk usage rather than hundreds of GiB of virtual holes, while keeping
        // exact byte counts for small regular files.
        meta.len().min(meta.blocks().saturating_mul(512))
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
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
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            total = total.saturating_add(allocated_file_bytes(&meta));
        } else if meta.is_dir() {
            total = total.saturating_add(dir_size_bounded(&path, depth + 1));
        }
    }
    total
}

/// Scans `<state_dir>` without following symlinks to report disk footprint per subsystem.
pub(crate) fn compute_storage_footprint(state_dir: &Path) -> StorageFootprint {
    if !state_dir.exists() {
        return StorageFootprint::default();
    }
    let pc = crate::policy::page_cache::page_cache_stats(state_dir);
    let page_cache_dir_bytes = dir_size_bounded(&state_dir.join("page-cache"), 0);
    let page_cache_bytes = page_cache_dir_bytes.max(pc.bytes);
    let evidence_bytes = dir_size_bounded(&state_dir.join("evidence"), 0);
    let artifacts_bytes = dir_size_bounded(&state_dir.join("artifacts"), 0);
    let cef_cache_bytes = dir_size_bounded(&state_dir.join("cef-cache"), 0);
    let data_bytes = dir_size_bounded(&state_dir.join("data"), 0);
    let stats_bytes = dir_size_bounded(&stats_dir(state_dir), 0);
    let stats_months = list_month_keys(state_dir).len();

    let mut other_bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some(
                    "page-cache"
                        | "evidence"
                        | "artifacts"
                        | "cef-cache"
                        | "data"
                        | "stats"
                        | "cef"
                )
            ) {
                continue;
            }
            other_bytes = other_bytes.saturating_add(dir_size_bounded(&entry.path(), 0));
        }
    }

    let total_bytes = page_cache_bytes
        .saturating_add(evidence_bytes)
        .saturating_add(artifacts_bytes)
        .saturating_add(cef_cache_bytes)
        .saturating_add(data_bytes)
        .saturating_add(stats_bytes)
        .saturating_add(other_bytes);

    StorageFootprint {
        page_cache_entries: pc.entries,
        page_cache_bytes,
        evidence_bytes,
        artifacts_bytes,
        cef_cache_bytes,
        data_bytes,
        stats_bytes,
        stats_months,
        other_bytes,
        total_bytes,
    }
}
