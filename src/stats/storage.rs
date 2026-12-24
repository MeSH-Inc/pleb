//! Lock-coordinated append-only journal and monthly rollup storage under `<state_dir>/stats/`.

use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::calendar::{civil_from_days, days_from_civil};
use crate::fs_private::{
    acquire_private_lock, acquire_private_lock_shared, cleanup_abandoned_atomic_temps,
    ensure_private_dir, remove_private_state_entry, try_acquire_private_lock,
    write_private_file_atomic,
};

use super::model::{
    DailyBucket, EffectiveStatsConfig, FailureEntry, FailureLogConfigSource, FailureLogMode,
    JournalLine, MonthlyLedger, StatsConfig, StatsEvent, LEDGER_SCHEMA_VERSION,
    MAX_FAILURE_LOG_ENTRIES, STATS_CONFIG_SCHEMA_VERSION,
};

pub(crate) const STATS_DIR_NAME: &str = "stats";
const LOCK_FILE_NAME: &str = "stats.lock";
const JOURNAL_FILE_NAME: &str = "journal.jsonl";
const CONFIG_FILE_NAME: &str = "config.json";
const FAILURES_FILE_NAME: &str = "failures.jsonl";
pub const FAILURE_LOG_ENV: &str = "PLEB_FAILURE_LOG";
/// Compact the append journal once it reaches 64 KiB (~300–500 events).
const COMPACT_THRESHOLD_BYTES: u64 = 64 * 1024;
/// Opportunistically trim `failures.jsonl` once it grows past 40 KiB (~200–250 lines).
const FAILURE_TRIM_THRESHOLD_BYTES: u64 = 40 * 1024;
/// Bound recursion depth when walking `<state_dir>` for storage footprint.
const MAX_STORAGE_WALK_DEPTH: usize = 8;

pub(crate) fn stats_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(STATS_DIR_NAME)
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
    opts.create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path)?;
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
    Ok(file)
}

fn open_private_read(path: &Path) -> std::io::Result<Option<File>> {
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    let current_uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != current_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to read stats file {}", path.display()),
        ));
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

fn read_jsonl_lossy<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<Vec<T>> {
    let Some(file) = open_private_read(path)? else {
        return Ok(Vec::new());
    };
    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            crate::log::warn!("skipping non-UTF-8 stats {label} line");
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<T>(trimmed) {
            Ok(parsed) => lines.push(parsed),
            Err(err) => {
                crate::log::warn!("skipping malformed stats {label} line: {err}");
            }
        }
    }
    Ok(lines)
}

fn read_journal_entries(journal_path: &Path) -> Result<Vec<JournalLine>> {
    read_jsonl_lossy(journal_path, "journal")
}

fn read_monthly_ledger(path: &Path) -> Result<Option<MonthlyLedger>> {
    let Some(mut file) = open_private_read(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let ledger: MonthlyLedger = serde_json::from_slice(&bytes)?;
    if ledger.schema_version != LEDGER_SCHEMA_VERSION {
        anyhow::bail!(
            "unsupported schema_version {} (supported: {LEDGER_SCHEMA_VERSION})",
            ledger.schema_version
        );
    }
    Ok(Some(ledger))
}

fn read_monthly_ledger_lossy(path: &Path, month: &str) -> MonthlyLedger {
    match read_monthly_ledger(path) {
        Ok(Some(ledger)) => ledger,
        Ok(None) => MonthlyLedger::new(month.to_string()),
        Err(err) => {
            crate::log::warn!("failed to load stats ledger {}: {err}", path.display());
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

    // Phase 1: load and validate ALL affected monthly ledgers before writing any file.
    // If any ledger fails to read/parse/validate, return Err immediately so no healthy
    // month is modified (preventing double-counting on retry) and journal.jsonl stays intact.
    let mut prepared: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(by_month.len());
    for (month_key, month_events) in by_month {
        let path = dir.join(format!("{month_key}.json"));
        let mut ledger = match read_monthly_ledger(&path) {
            Ok(Some(existing)) => existing,
            Ok(None) => MonthlyLedger::new(month_key.clone()),
            Err(err) => {
                crate::log::warn!(
                    "aborting stats compaction for {month_key} to preserve existing ledger and journal: {err}"
                );
                return Err(err.context(format!("aborted stats compaction for {month_key}")));
            }
        };
        for (day_key, event) in month_events {
            ledger.days.entry(day_key).or_default().apply(&event);
        }
        let encoded = serde_json::to_vec(&ledger)?;
        prepared.push((path, encoded));
    }

    // Phase 2: commit all validated monthly ledgers, then remove the journal.
    let mut compacted_any = false;
    for (path, encoded) in prepared {
        write_private_file_atomic(&path, &encoded)?;
        cleanup_abandoned_atomic_temps(&path);
        compacted_any = true;
    }

    remove_private_state_entry(&journal_path)?;
    Ok(compacted_any)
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
        let ledger = read_monthly_ledger_lossy(&dir.join(format!("{month}.json")), month);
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
        let ledger = read_monthly_ledger_lossy(&dir.join(format!("{month}.json")), &month);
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

/// Reads `<state_dir>/stats/config.json` without creating any directories or files.
/// Returns `(mode, file_present)` defaulting to `(FailureLogMode::On, false)` only when absent;
/// unreadable, corrupt, or unsupported config files fail closed to `(FailureLogMode::Off, true)`.
fn read_persisted_config(state_dir: &Path) -> (FailureLogMode, bool) {
    let path = stats_dir(state_dir).join(CONFIG_FILE_NAME);
    let mut file = match open_private_read(&path) {
        Ok(Some(file)) => file,
        Ok(None) => return (FailureLogMode::On, false),
        Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
            crate::log::debug!(
                "stats failure log disabled (fail-closed): non-directory path {}: {err}",
                path.display()
            );
            return (FailureLogMode::Off, true);
        }
        Err(err) => {
            crate::log::warn!(
                "stats failure log disabled (fail-closed): failed to read {}: {err}",
                path.display()
            );
            return (FailureLogMode::Off, true);
        }
    };
    let mut bytes = Vec::new();
    if let Err(err) = file.read_to_end(&mut bytes) {
        crate::log::warn!(
            "stats failure log disabled (fail-closed): failed to read {}: {err}",
            path.display()
        );
        return (FailureLogMode::Off, true);
    }
    match serde_json::from_slice::<StatsConfig>(&bytes) {
        Ok(cfg) if cfg.schema_version == STATS_CONFIG_SCHEMA_VERSION => (cfg.failure_log, true),
        Ok(cfg) => {
            crate::log::warn!(
                "stats failure log disabled (fail-closed): unsupported schema_version {} in {}",
                cfg.schema_version,
                path.display()
            );
            (FailureLogMode::Off, true)
        }
        Err(err) => {
            crate::log::warn!(
                "stats failure log disabled (fail-closed): corrupt config {}: {err}",
                path.display()
            );
            (FailureLogMode::Off, true)
        }
    }
}

/// Resolves the effective stats configuration from `PLEB_FAILURE_LOG`, `<state_dir>/stats/config.json`, or default.
pub fn resolve_stats_config(state_dir: &Path) -> EffectiveStatsConfig {
    let config_path = stats_dir(state_dir).join(CONFIG_FILE_NAME);
    let (persisted, has_config) = read_persisted_config(state_dir);
    let (failure_log, source) = match std::env::var(FAILURE_LOG_ENV) {
        Ok(raw) if !raw.trim().is_empty() => match FailureLogMode::parse_env(&raw) {
            Some(mode) => (mode, FailureLogConfigSource::Env),
            None => {
                crate::log::warn!(
                    "ignoring {}={raw:?}; expected on, host, or off",
                    FAILURE_LOG_ENV
                );
                if has_config {
                    (persisted, FailureLogConfigSource::Config)
                } else {
                    (FailureLogMode::On, FailureLogConfigSource::Default)
                }
            }
        },
        _ => {
            if has_config {
                (persisted, FailureLogConfigSource::Config)
            } else {
                (FailureLogMode::On, FailureLogConfigSource::Default)
            }
        }
    };
    EffectiveStatsConfig {
        failure_log,
        source,
        persisted_failure_log: persisted,
        max_failure_entries: MAX_FAILURE_LOG_ENTRIES,
        config_path: config_path.display().to_string(),
    }
}

/// Persists `failure_log` mode into `<state_dir>/stats/config.json` (`0o600`, atomic write).
pub fn set_failure_log_mode(
    state_dir: &Path,
    mode: FailureLogMode,
) -> Result<EffectiveStatsConfig> {
    let dir = stats_dir(state_dir);
    ensure_private_dir(state_dir)?;
    ensure_private_dir(&dir)?;
    let _exclusive = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
    let path = dir.join(CONFIG_FILE_NAME);
    let cfg = StatsConfig {
        schema_version: STATS_CONFIG_SCHEMA_VERSION,
        failure_log: mode,
    };
    let encoded = serde_json::to_vec_pretty(&cfg)?;
    write_private_file_atomic(&path, &encoded)?;
    cleanup_abandoned_atomic_temps(&path);
    Ok(resolve_stats_config(state_dir))
}

fn read_failure_entries(path: &Path) -> Result<Vec<FailureEntry>> {
    read_jsonl_lossy(path, "failure")
}

fn rewrite_failure_entries(dir: &Path, entries: &[FailureEntry]) -> Result<()> {
    let path = dir.join(FAILURES_FILE_NAME);
    if entries.is_empty() {
        let _ = remove_private_state_entry(&path);
        cleanup_abandoned_atomic_temps(&path);
        return Ok(());
    }
    let mut buf = Vec::with_capacity(entries.len() * 192);
    for entry in entries {
        serde_json::to_writer(&mut buf, entry)?;
        buf.push(b'\n');
    }
    write_private_file_atomic(&path, &buf)?;
    cleanup_abandoned_atomic_temps(&path);
    Ok(())
}

fn trim_failures_under_exclusive_lock(dir: &Path) -> Result<Vec<FailureEntry>> {
    let path = dir.join(FAILURES_FILE_NAME);
    let mut entries = read_failure_entries(&path)?;
    if entries.len() > MAX_FAILURE_LOG_ENTRIES {
        let drop_count = entries.len() - MAX_FAILURE_LOG_ENTRIES;
        entries.drain(..drop_count);
        rewrite_failure_entries(dir, &entries)?;
    }
    Ok(entries)
}

fn trim_failures_nonblocking(dir: &Path) -> Result<bool> {
    let Some(_exclusive) = try_acquire_private_lock(&dir.join(LOCK_FILE_NAME))? else {
        return Ok(false);
    };
    let _ = trim_failures_under_exclusive_lock(dir)?;
    Ok(true)
}

/// Appends one redacted failure entry to `<state_dir>/stats/failures.jsonl` under `LOCK_SH`.
/// Opportunistically trims the ring buffer to `MAX_FAILURE_LOG_ENTRIES`.
pub(crate) fn append_failure_entry(state_dir: &Path, entry: &FailureEntry) -> Result<()> {
    let dir = stats_dir(state_dir);
    ensure_private_dir(state_dir)?;
    ensure_private_dir(&dir)?;

    let mut payload = serde_json::to_vec(entry)?;
    payload.push(b'\n');

    let lock_path = dir.join(LOCK_FILE_NAME);
    let failures_path = dir.join(FAILURES_FILE_NAME);
    let file_len = {
        let _shared = acquire_private_lock_shared(&lock_path)?;
        let mut file = open_private_append(&failures_path)?;
        file.write_all(&payload)?;
        file.metadata().map(|m| m.len()).unwrap_or(0)
    };

    if file_len >= FAILURE_TRIM_THRESHOLD_BYTES {
        let _ = trim_failures_nonblocking(&dir);
    }
    Ok(())
}

/// Loaded bounded failures plus window counts.
pub(crate) struct LoadedFailures {
    pub stored: usize,
    pub total_in_window: usize,
    pub entries: Vec<FailureEntry>,
}

/// Loads recent failures overlapping `[start_day, end_day]`, newest first, capped at `limit`.
/// Trims `failures.jsonl` to `MAX_FAILURE_LOG_ENTRIES` if writable and oversized.
pub(crate) fn load_failures(
    state_dir: &Path,
    start_day: Option<i64>,
    end_day: i64,
    limit: usize,
) -> Result<LoadedFailures> {
    let dir = stats_dir(state_dir);
    let path = dir.join(FAILURES_FILE_NAME);
    if !path.exists() {
        return Ok(LoadedFailures {
            stored: 0,
            total_in_window: 0,
            entries: Vec::new(),
        });
    }

    let mut all = {
        let _shared = acquire_private_lock_shared(&dir.join(LOCK_FILE_NAME)).ok();
        read_failure_entries(&path)?
    };
    if all.len() > MAX_FAILURE_LOG_ENTRIES {
        if let Ok(Some(_guard)) = try_acquire_private_lock(&dir.join(LOCK_FILE_NAME)) {
            if let Ok(trimmed) = trim_failures_under_exclusive_lock(&dir) {
                all = trimmed;
            }
        }
        if all.len() > MAX_FAILURE_LOG_ENTRIES {
            let drop_count = all.len() - MAX_FAILURE_LOG_ENTRIES;
            all.drain(..drop_count);
        }
    }

    let stored = all.len();
    let mut filtered: Vec<FailureEntry> = all
        .into_iter()
        .filter(|entry| {
            let day_num = utc_day_number(entry.ts);
            if let Some(start) = start_day {
                if day_num < start {
                    return false;
                }
            }
            day_num <= end_day
        })
        .collect();
    let total_in_window = filtered.len();
    filtered.reverse();
    if filtered.len() > limit {
        filtered.truncate(limit);
    }
    Ok(LoadedFailures {
        stored,
        total_in_window,
        entries: filtered,
    })
}

/// Counts entries currently stored in `failures.jsonl` without mutating `<state_dir>`.
pub(crate) fn count_stored_failures(state_dir: &Path) -> usize {
    let dir = stats_dir(state_dir);
    let path = dir.join(FAILURES_FILE_NAME);
    if !path.exists() {
        return 0;
    }
    let _shared = acquire_private_lock_shared(&dir.join(LOCK_FILE_NAME)).ok();
    read_failure_entries(&path)
        .map(|v| v.len().min(MAX_FAILURE_LOG_ENTRIES))
        .unwrap_or(0)
}

/// Clears `<state_dir>/stats/failures.jsonl` while preserving monthly ledgers and `config.json`.
/// Called by `pleb session clear` and `pleb stats reset --failures`.
pub fn clear_failure_log(state_dir: &Path) -> Result<bool> {
    let dir = stats_dir(state_dir);
    let path = dir.join(FAILURES_FILE_NAME);
    if std::fs::symlink_metadata(&path).is_err() {
        return Ok(false);
    }
    ensure_private_dir(&dir)?;
    let _exclusive = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
    let existed = std::fs::symlink_metadata(&path).is_ok();
    if existed {
        remove_private_state_entry(&path)?;
    }
    cleanup_abandoned_atomic_temps(&path);
    Ok(existed)
}

/// Summary returned by `pleb stats reset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResetOutcome {
    pub cleared_all: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    pub months_removed: Vec<String>,
    pub journal_cleared: bool,
    pub failures_cleared: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub failures_pruned: usize,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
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

/// Removes all ledger history (`before == None`), prunes monthly files and failure entries
/// strictly before `YYYY-MM`, or clears only `failures.jsonl` when `failures_only == true`.
/// Always preserves `<state_dir>/stats/config.json`.
pub fn reset_stats(
    state_dir: &Path,
    before: Option<&str>,
    failures_only: bool,
) -> Result<ResetOutcome> {
    if failures_only {
        let failures_cleared = clear_failure_log(state_dir)?;
        return Ok(ResetOutcome {
            cleared_all: false,
            before: None,
            months_removed: Vec::new(),
            journal_cleared: false,
            failures_cleared,
            failures_pruned: 0,
        });
    }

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
            failures_cleared: false,
            failures_pruned: 0,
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
            let failures_path = dir.join(FAILURES_FILE_NAME);
            let failures_cleared = std::fs::symlink_metadata(&failures_path).is_ok();
            if failures_cleared {
                remove_private_state_entry(&failures_path)?;
            }
            cleanup_abandoned_atomic_temps(&failures_path);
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
                failures_cleared,
                failures_pruned: 0,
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
            let mut failures_pruned = 0usize;
            if let Some((y, m)) = parse_month_key(&before_month) {
                let cutoff_day = days_from_civil(y, m, 1);
                let failures_path = dir.join(FAILURES_FILE_NAME);
                if failures_path.exists() {
                    let entries = read_failure_entries(&failures_path)?;
                    let original_len = entries.len();
                    let kept: Vec<FailureEntry> = entries
                        .into_iter()
                        .filter(|e| utc_day_number(e.ts) >= cutoff_day)
                        .collect();
                    failures_pruned = original_len.saturating_sub(kept.len());
                    if failures_pruned > 0 {
                        rewrite_failure_entries(&dir, &kept)?;
                    }
                }
            }
            Ok(ResetOutcome {
                cleared_all: false,
                before: Some(before_month),
                months_removed,
                journal_cleared: false,
                failures_cleared: false,
                failures_pruned,
            })
        }
    }
}

/// Point-in-time disk usage of `<state_dir>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StorageFootprint {
    pub page_cache_entries: usize,
    pub page_cache_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub search_cache_entries: usize,
    #[serde(default, skip_serializing_if = "super::model::is_zero")]
    pub search_cache_bytes: u64,
    pub evidence_bytes: u64,
    pub artifacts_bytes: u64,
    pub cef_cache_bytes: u64,
    pub data_bytes: u64,
    pub stats_bytes: u64,
    pub stats_months: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub failure_log_entries: usize,
    #[serde(default, skip_serializing_if = "super::model::is_zero")]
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

fn page_cache_footprint(cache_dir: &Path) -> (usize, u64) {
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
    let mut logical_plebcache_bytes = 0u64;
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
            if Path::new(&file_name).extension().and_then(|e| e.to_str()) == Some("plebcache") {
                count += 1;
                logical_plebcache_bytes = logical_plebcache_bytes.saturating_add(meta.len());
            }
        } else if file_type.is_dir() {
            dir_bytes = dir_bytes.saturating_add(dir_size_bounded(&entry.path(), 1));
        }
    }
    (count, dir_bytes.max(logical_plebcache_bytes))
}

fn search_cache_footprint(cache_dir: &Path) -> (usize, u64) {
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
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        bytes = bytes.saturating_add(allocated_file_bytes(&meta));
        let file_name = entry.file_name();
        if Path::new(&file_name).extension().and_then(|e| e.to_str()) == Some("json") {
            count += 1;
        }
    }
    (count, bytes)
}

/// Scans `<state_dir>` without following symlinks to report disk footprint per subsystem.
pub(crate) fn compute_storage_footprint(state_dir: &Path) -> StorageFootprint {
    if !state_dir.exists() {
        return StorageFootprint::default();
    }
    let (page_cache_entries, page_cache_bytes) =
        page_cache_footprint(&state_dir.join("page-cache"));
    let (search_cache_entries, search_cache_bytes) =
        search_cache_footprint(&state_dir.join("search-cache"));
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

#[cfg(test)]
mod durability_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(9100);

    fn temp_state(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/pleb-t-{}-stats-{tag}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn compaction_aborts_and_preserves_ledger_and_journal_on_corrupt_or_future_ledger() {
        let state = temp_state("abort-compact");
        let dir = stats_dir(&state);
        ensure_private_dir(&dir).unwrap();
        let nov_day = days_from_civil(2026, 11, 15);
        let dec_day = days_from_civil(2026, 12, 16);
        let nov_ts = nov_day as u64 * 86_400 + 3600;
        let dec_ts = dec_day as u64 * 86_400 + 3600;
        let event = StatsEvent::Evidence {
            surface: crate::surface::CallerSurface::Cli,
            op: super::super::model::EvidenceOpKind::Capture,
            ok: true,
        };
        // Seed a healthy prior month (2026-11) with 1 compacted event, then append 1 new event
        // to BOTH the healthy month (2026-11) and the failing month (2026-12).
        let mut nov_ledger = MonthlyLedger::new("2026-11".to_string());
        nov_ledger
            .days
            .entry("2026-11-15".to_string())
            .or_default()
            .apply(&event);
        let nov_initial_bytes = serde_json::to_vec(&nov_ledger).unwrap();
        let nov_path = dir.join("2026-11.json");
        let dec_path = dir.join("2026-12.json");
        write_private_file_atomic(&nov_path, &nov_initial_bytes).unwrap();
        append_event_at(&state, event.clone(), nov_ts).unwrap();
        append_event_at(&state, event, dec_ts).unwrap();
        let journal_path = dir.join(JOURNAL_FILE_NAME);
        let journal_initial_bytes = std::fs::read(&journal_path).unwrap();

        // 1. Future schema version in 2026-12: compaction must abort without modifying 2026-11 or 2026-12!
        let future_bytes = br#"{"schema_version":99,"month":"2026-12","days":{}}"#;
        write_private_file_atomic(&dec_path, future_bytes).unwrap();
        assert!(compact_blocking(&state).is_err());
        assert!(compact_blocking(&state).is_err());
        assert_eq!(std::fs::read(&nov_path).unwrap(), nov_initial_bytes);
        assert_eq!(std::fs::read(&dec_path).unwrap(), future_bytes);
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal_initial_bytes);

        // load_days must still accurately report 2026-11's 1 compacted + 1 journal event = 2 (no double-count).
        let loaded = load_days(&state, Some(nov_day), dec_day).unwrap();
        assert_eq!(loaded.days["2026-11-15"].evidence.captures, 2);
        assert_eq!(loaded.days["2026-12-16"].evidence.captures, 1);

        // reset --before must propagate the aborted compaction error and NOT prune 2026-11.
        assert!(reset_stats(&state, Some("2026-12"), false).is_err());
        assert!(nov_path.exists());
        assert_eq!(std::fs::read(&nov_path).unwrap(), nov_initial_bytes);

        // 2. Corrupt JSON ledger in 2026-12: compaction must abort and leave ALL files intact!
        let corrupt_bytes = b"{not-valid-json";
        write_private_file_atomic(&dec_path, corrupt_bytes).unwrap();
        assert!(compact_blocking(&state).is_err());
        assert!(compact_blocking(&state).is_err());
        assert_eq!(std::fs::read(&nov_path).unwrap(), nov_initial_bytes);
        assert_eq!(std::fs::read(&dec_path).unwrap(), corrupt_bytes);
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal_initial_bytes);

        let loaded_after_corrupt = load_days(&state, Some(nov_day), dec_day).unwrap();
        assert_eq!(loaded_after_corrupt.days["2026-11-15"].evidence.captures, 2);
        assert_eq!(loaded_after_corrupt.days["2026-12-16"].evidence.captures, 1);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn corrupt_or_unsupported_stats_config_fails_closed_to_off() {
        let state = temp_state("cfg-failclosed");
        // Missing config defaults to On.
        let missing = resolve_stats_config(&state);
        assert_eq!(missing.failure_log, FailureLogMode::On);
        assert_eq!(missing.source, FailureLogConfigSource::Default);

        let dir = stats_dir(&state);
        ensure_private_dir(&dir).unwrap();
        let cfg_path = dir.join(CONFIG_FILE_NAME);

        // Corrupt JSON fails closed to Off.
        write_private_file_atomic(&cfg_path, b"{broken").unwrap();
        let corrupt = resolve_stats_config(&state);
        assert_eq!(corrupt.failure_log, FailureLogMode::Off);
        assert_eq!(corrupt.persisted_failure_log, FailureLogMode::Off);

        // Unsupported schema_version fails closed to Off.
        write_private_file_atomic(&cfg_path, br#"{"schema_version":99,"failure_log":"on"}"#)
            .unwrap();
        let future = resolve_stats_config(&state);
        assert_eq!(future.failure_log, FailureLogMode::Off);
        assert_eq!(future.persisted_failure_log, FailureLogMode::Off);

        let _ = std::fs::remove_dir_all(&state);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn macos_bulk_walk_matches_portable_walk_with_sparse_symlinks_and_depth_limit() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SEQ: AtomicUsize = AtomicUsize::new(7100);
        let root = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("small.txt"), b"hello world").unwrap();
        std::fs::write(root.join("a/medium.bin"), vec![0x42u8; 8192]).unwrap();
        std::fs::write(root.join("a/b/c/leaf.txt"), b"deep leaf").unwrap();

        // Sparse 64 MiB hole with zero allocated blocks.
        let sparse = std::fs::File::create(root.join("a/sparse.bin")).unwrap();
        sparse.set_len(64 * 1024 * 1024).unwrap();
        drop(sparse);

        // External target that symlinks must never traverse or count.
        let external = root.with_extension("ext");
        let _ = std::fs::remove_dir_all(&external);
        std::fs::create_dir_all(&external).unwrap();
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

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }
}
