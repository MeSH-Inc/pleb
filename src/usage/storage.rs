//! Lock-coordinated append-only journal and monthly rollup storage under `<state_dir>/stats/`.

use anyhow::Result;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::calendar::{civil_from_days, days_from_civil, now_unix_secs};
use crate::fs_private::{
    acquire_private_lock, acquire_private_lock_shared, cleanup_abandoned_atomic_temps,
    ensure_private_dir, is_zero_usize, open_private_append, open_private_read_optional,
    remove_private_state_entry, scan_jsonl_lines, sync_private_dir, try_acquire_private_lock,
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
const PENDING_BATCH_PREFIX: &str = "journal.pending.";
const PENDING_BATCH_SUFFIX: &str = ".jsonl";
const CONFIG_FILE_NAME: &str = "config.json";
const FAILURES_FILE_NAME: &str = "failures.jsonl";
pub const FAILURE_LOG_ENV: &str = "PLEB_FAILURE_LOG";
/// Compact the append journal once it reaches 64 KiB (~300–500 events).
const COMPACT_THRESHOLD_BYTES: u64 = 64 * 1024;
/// Opportunistically trim `failures.jsonl` once it grows past 40 KiB (~200–250 lines).
const FAILURE_TRIM_THRESHOLD_BYTES: u64 = 40 * 1024;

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
    if trimmed.len() != 10 || trimmed.as_bytes()[7] != b'-' {
        return None;
    }
    let (year, month) = parse_month_key(&trimmed[..7])?;
    let day: u32 = trimmed[8..10].parse().ok()?;
    let day_num = days_from_civil(year, month, day);
    ((1..=31).contains(&day) && civil_from_days(day_num) == (year, month, day)).then_some(day_num)
}

fn in_day_window(day_num: i64, start_day: Option<i64>, end_day: i64) -> bool {
    start_day.is_none_or(|start| day_num >= start) && day_num <= end_day
}

fn remove_file_and_temps(path: &Path) -> Result<bool> {
    let existed = std::fs::symlink_metadata(path).is_ok();
    if existed {
        remove_private_state_entry(path)?;
    }
    cleanup_abandoned_atomic_temps(path);
    Ok(existed)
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

fn append_jsonl_locked<T: Serialize>(
    state_dir: &Path,
    file_name: &str,
    row: &T,
    trim_threshold: u64,
    on_threshold: impl FnOnce(&Path),
) -> Result<()> {
    let dir = stats_dir(state_dir);
    ensure_private_dir(state_dir)?;
    ensure_private_dir(&dir)?;

    let mut payload = serde_json::to_vec(row)?;
    payload.push(b'\n');

    let file_len = {
        let _shared = acquire_private_lock_shared(&dir.join(LOCK_FILE_NAME))?;
        let mut file = open_private_append(&dir.join(file_name))?;
        file.write_all(&payload)?;
        file.metadata().map(|m| m.len()).unwrap_or(0)
    };
    if file_len >= trim_threshold {
        on_threshold(&dir);
    }
    Ok(())
}

fn with_nonblocking_lock<T>(dir: &Path, f: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
    let Some(_exclusive) = try_acquire_private_lock(&dir.join(LOCK_FILE_NAME))? else {
        return Ok(None);
    };
    f().map(Some)
}

/// Appends one event at `epoch_secs` under a shared lock (`LOCK_SH`).
/// Triggers a non-blocking compaction if the journal exceeds `COMPACT_THRESHOLD_BYTES`.
pub(crate) fn append_event_at(state_dir: &Path, event: StatsEvent, epoch_secs: u64) -> Result<()> {
    append_jsonl_locked(
        state_dir,
        JOURNAL_FILE_NAME,
        &JournalLine {
            ts: epoch_secs,
            e: event,
        },
        COMPACT_THRESHOLD_BYTES,
        |dir| {
            let _ = with_nonblocking_lock(dir, || compact_under_exclusive_lock(dir));
        },
    )
}

fn is_valid_batch_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn new_journal_batch_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("failed to generate stats journal batch ID"))?;
    let mut id = format!("{:016x}-", now_unix_secs());
    for b in bytes {
        let _ = write!(&mut id, "{b:02x}");
    }
    Ok(id)
}

fn pending_batch_path(dir: &Path, batch_id: &str) -> PathBuf {
    dir.join(format!(
        "{PENDING_BATCH_PREFIX}{batch_id}{PENDING_BATCH_SUFFIX}"
    ))
}

fn list_pending_batch_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut batches = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(batch_id) = name_str
            .strip_prefix(PENDING_BATCH_PREFIX)
            .and_then(|rest| rest.strip_suffix(PENDING_BATCH_SUFFIX))
        else {
            continue;
        };
        if !is_valid_batch_id(batch_id) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() && !meta.file_type().is_symlink() {
            batches.push((batch_id.to_string(), path));
        }
    }
    batches.sort_by(|a, b| a.0.cmp(&b.0));
    batches
}

fn has_nonempty_regular_journal(journal_path: &Path) -> Result<bool> {
    let meta = match std::fs::symlink_metadata(journal_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    Ok(meta.file_type().is_file() && !meta.file_type().is_symlink() && meta.len() > 0)
}

/// Blocking compaction executed by `pleb stats` before reading rollups.
pub(crate) fn compact_blocking(state_dir: &Path) -> Result<bool> {
    let dir = stats_dir(state_dir);
    if !dir.exists() {
        return Ok(false);
    }
    let has_pending = !list_pending_batch_files(&dir).is_empty();
    let has_journal = has_nonempty_regular_journal(&dir.join(JOURNAL_FILE_NAME))?;
    if !has_pending && !has_journal {
        return Ok(false);
    }
    let _exclusive = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
    compact_under_exclusive_lock(&dir)
}

fn read_jsonl_lossy<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<Vec<T>> {
    let Some(file) = open_private_read_optional(path)? else {
        return Ok(Vec::new());
    };
    let mut lines = Vec::new();
    scan_jsonl_lines::<std::io::Error, _>(file, |raw| {
        let Ok(line) = std::str::from_utf8(raw) else {
            crate::log::warn!("skipping non-UTF-8 stats {label} line");
            return Ok(true);
        };
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            match serde_json::from_str::<T>(trimmed) {
                Ok(parsed) => lines.push(parsed),
                Err(err) => crate::log::warn!("skipping malformed stats {label} line: {err}"),
            }
        }
        Ok(true)
    })?;
    Ok(lines)
}

fn read_journal_entries(journal_path: &Path) -> Result<Vec<JournalLine>> {
    read_jsonl_lossy(journal_path, "journal")
}

fn read_monthly_ledger(path: &Path) -> Result<Option<MonthlyLedger>> {
    let Some(mut file) = open_private_read_optional(path)? else {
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

fn group_entries_by_month(
    entries: Vec<JournalLine>,
) -> BTreeMap<String, Vec<(String, StatsEvent)>> {
    let mut by_month: BTreeMap<String, Vec<(String, StatsEvent)>> = BTreeMap::new();
    for entry in entries {
        let (day_key, month_key) = utc_date_and_month(entry.ts);
        by_month
            .entry(month_key)
            .or_default()
            .push((day_key, entry.e));
    }
    by_month
}

/// Loads and validates ALL affected monthly ledgers before any file is rotated or replaced.
/// Skips months whose ledger already records `batch_id` so retried compactions apply every
/// journal batch at most once per month.
fn prepare_compaction_writes(
    dir: &Path,
    by_month: BTreeMap<String, Vec<(String, StatsEvent)>>,
    batch_id: &str,
) -> Result<Vec<(PathBuf, Vec<u8>)>> {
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
        if ledger.has_applied_batch(batch_id) {
            continue;
        }
        for (day_key, event) in month_events {
            ledger.days.entry(day_key).or_default().apply(&event);
        }
        ledger.record_applied_batch(batch_id.to_string());
        let encoded = serde_json::to_vec(&ledger)?;
        prepared.push((path, encoded));
    }
    Ok(prepared)
}

fn commit_prepared_and_remove_batch(
    dir: &Path,
    prepared: Vec<(PathBuf, Vec<u8>)>,
    batch_path: &Path,
) -> Result<()> {
    for (path, encoded) in prepared {
        write_private_file_atomic(&path, &encoded)?;
        cleanup_abandoned_atomic_temps(&path);
    }
    remove_private_state_entry(batch_path)?;
    let _ = sync_private_dir(dir);
    Ok(())
}

fn compact_under_exclusive_lock(dir: &Path) -> Result<bool> {
    let mut compacted_any = false;

    // Step 1: Finish any immutable pending batches left behind by a prior interrupted compaction.
    for (batch_id, pending_path) in list_pending_batch_files(dir) {
        let entries = read_journal_entries(&pending_path)?;
        if entries.is_empty() {
            remove_private_state_entry(&pending_path)?;
            let _ = sync_private_dir(dir);
            continue;
        }
        let by_month = group_entries_by_month(entries);
        let prepared = prepare_compaction_writes(dir, by_month, &batch_id)?;
        commit_prepared_and_remove_batch(dir, prepared, &pending_path)?;
        compacted_any = true;
    }

    // Step 2: Validate all affected monthly ledgers BEFORE rotating `journal.jsonl` so a
    // validation failure leaves every ledger and `journal.jsonl` completely untouched.
    let journal_path = dir.join(JOURNAL_FILE_NAME);
    if !has_nonempty_regular_journal(&journal_path)? {
        if std::fs::symlink_metadata(&journal_path).is_ok_and(|m| !m.file_type().is_symlink()) {
            let _ = remove_private_state_entry(&journal_path);
        }
        return Ok(compacted_any);
    }

    let entries = read_journal_entries(&journal_path)?;
    if entries.is_empty() {
        let _ = remove_private_state_entry(&journal_path);
        return Ok(compacted_any);
    }

    let batch_id = new_journal_batch_id()?;
    let by_month = group_entries_by_month(entries);
    let prepared = prepare_compaction_writes(dir, by_month, &batch_id)?;

    // Step 3: Rotate `journal.jsonl` to an immutable pending batch before replacing any ledger,
    // so new appends land in a fresh journal and crashes resume idempotently via `batch_id`.
    let pending_path = pending_batch_path(dir, &batch_id);
    std::fs::rename(&journal_path, &pending_path)?;
    let _ = sync_private_dir(dir);

    commit_prepared_and_remove_batch(dir, prepared, &pending_path)?;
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

    let compact_err = compact_blocking(state_dir).err();
    if let Some(ref err) = compact_err {
        crate::log::debug!("stats compaction skipped (falling back to read-only fold): {err}");
    }

    // Hold a shared lock while reading monthly rollups and any uncompacted batch files
    // so readers observe a consistent snapshot across months and never double-fold a
    // pending batch already recorded in a month's `applied_journal_batches`.
    let _shared_guard = acquire_private_lock_shared(&dir.join(LOCK_FILE_NAME)).ok();

    let mut pending_batches: Vec<(Option<String>, Vec<JournalLine>)> = Vec::new();
    if compact_err.is_some() {
        for (batch_id, path) in list_pending_batch_files(&dir) {
            if let Ok(lines) = read_journal_entries(&path) {
                pending_batches.push((Some(batch_id), lines));
            }
        }
        if let Ok(lines) = read_journal_entries(&dir.join(JOURNAL_FILE_NAME)) {
            pending_batches.push((None, lines));
        }
    }

    let all_months = list_month_keys(state_dir);
    let wanted_range = start_day.map(|start| {
        let (sy, sm, _) = civil_from_days(start);
        let (ey, em, _) = civil_from_days(end_day);
        (format_utc_month(sy, sm), format_utc_month(ey, em))
    });

    let mut ledger_since: Option<String> = None;
    let mut days: BTreeMap<String, DailyBucket> = BTreeMap::new();
    let mut applied_by_month: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for month in &all_months {
        let in_window = wanted_range
            .as_ref()
            .is_none_or(|(start_m, end_m)| month >= start_m && month <= end_m);
        if ledger_since.is_some() && !in_window && pending_batches.is_empty() {
            if wanted_range
                .as_ref()
                .is_some_and(|(_, end_m)| month > end_m)
            {
                break;
            }
            continue;
        }
        let ledger = read_monthly_ledger_lossy(&dir.join(format!("{month}.json")), month);
        if !pending_batches.is_empty() && !ledger.applied_journal_batches.is_empty() {
            applied_by_month.insert(
                month.clone(),
                ledger.applied_journal_batches.iter().cloned().collect(),
            );
        }
        if ledger_since.is_none() {
            if let Some((first, _)) = ledger.days.iter().find(|(_, b)| !b.is_empty()) {
                ledger_since = Some(first.clone());
            }
        }
        if !in_window {
            continue;
        }
        for (day_key, bucket) in ledger.days {
            if !bucket.is_empty()
                && parse_date_key(&day_key).is_some_and(|d| in_day_window(d, start_day, end_day))
            {
                days.entry(day_key).or_default().merge(&bucket);
            }
        }
    }

    for (maybe_batch_id, lines) in pending_batches {
        for line in lines {
            let day_num = utc_day_number(line.ts);
            let (day_key, month_key) = utc_date_and_month(line.ts);
            if maybe_batch_id.as_deref().is_some_and(|bid| {
                applied_by_month
                    .get(&month_key)
                    .is_some_and(|applied| applied.contains(bid))
            }) {
                continue;
            }
            if ledger_since.as_deref().is_none_or(|e| day_key.as_str() < e) {
                ledger_since = Some(day_key.clone());
            }
            if in_day_window(day_num, start_day, end_day) {
                days.entry(day_key).or_default().apply(&line.e);
            }
        }
    }

    Ok(LoadedDays { days, ledger_since })
}

/// Reads `<state_dir>/stats/config.json` without creating any directories or files.
/// Returns `(mode, file_present)` defaulting to `(FailureLogMode::On, false)` only when absent;
/// unreadable, corrupt, or unsupported config files fail closed to `(FailureLogMode::Off, true)`.
fn read_persisted_config(state_dir: &Path) -> (FailureLogMode, bool) {
    let path = stats_dir(state_dir).join(CONFIG_FILE_NAME);
    let fail = |msg: String| {
        crate::log::warn!("stats failure log disabled (fail-closed): {msg}");
        (FailureLogMode::Off, true)
    };
    let mut file = match open_private_read_optional(&path) {
        Ok(Some(file)) => file,
        Ok(None) => return (FailureLogMode::On, false),
        Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
            crate::log::debug!(
                "stats failure log disabled (fail-closed): non-directory path {}: {err}",
                path.display()
            );
            return (FailureLogMode::Off, true);
        }
        Err(err) => return fail(format!("failed to read {}: {err}", path.display())),
    };
    let mut bytes = Vec::new();
    if let Err(err) = file.read_to_end(&mut bytes) {
        return fail(format!("failed to read {}: {err}", path.display()));
    }
    match serde_json::from_slice::<StatsConfig>(&bytes) {
        Ok(cfg) if cfg.schema_version == STATS_CONFIG_SCHEMA_VERSION => (cfg.failure_log, true),
        Ok(cfg) => fail(format!(
            "unsupported schema_version {} in {}",
            cfg.schema_version,
            path.display()
        )),
        Err(err) => fail(format!("corrupt config {}: {err}", path.display())),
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

/// Appends one redacted failure entry to `<state_dir>/stats/failures.jsonl` under `LOCK_SH`.
/// Opportunistically trims the ring buffer to `MAX_FAILURE_LOG_ENTRIES`.
pub(crate) fn append_failure_entry(state_dir: &Path, entry: &FailureEntry) -> Result<()> {
    append_jsonl_locked(
        state_dir,
        FAILURES_FILE_NAME,
        entry,
        FAILURE_TRIM_THRESHOLD_BYTES,
        |dir| {
            let _ = with_nonblocking_lock(dir, || trim_failures_under_exclusive_lock(dir));
        },
    )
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
    let existed = remove_file_and_temps(&path)?;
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
            let mut journal_cleared = remove_file_and_temps(&dir.join(JOURNAL_FILE_NAME))?;
            for (_, pending_path) in list_pending_batch_files(&dir) {
                journal_cleared |= remove_file_and_temps(&pending_path)?;
            }
            let failures_cleared = remove_file_and_temps(&dir.join(FAILURES_FILE_NAME))?;
            for month in &months_removed {
                let _ = remove_file_and_temps(&dir.join(format!("{month}.json")))?;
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
                    let _ = remove_file_and_temps(&dir.join(format!("{month}.json")))?;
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

    #[test]
    fn partial_compaction_retries_and_fallback_read_count_every_batch_once() {
        let state = temp_state("idempotent-compact");
        let dir = stats_dir(&state);
        ensure_private_dir(&dir).unwrap();
        let jan_day = days_from_civil(2026, 1, 10);
        let feb_day = days_from_civil(2026, 2, 11);
        let jan_ts = jan_day as u64 * 86_400 + 60;
        let feb_ts = feb_day as u64 * 86_400 + 60;
        let event = StatsEvent::Evidence {
            surface: crate::surface::CallerSurface::Cli,
            op: super::super::model::EvidenceOpKind::Capture,
            ok: true,
        };

        // Simulate crash right after month 1 (2026-01.json) committed its batch checkpoint,
        // while month 2 (2026-02.json) has not been written yet and the immutable pending batch
        // file is still on disk.
        let batch_id = "0000000069610000-0123456789abcdef0123456789abcdef".to_string();
        let pending_path = pending_batch_path(&dir, &batch_id);
        let mut pending_bytes = serde_json::to_vec(&JournalLine {
            ts: jan_ts,
            e: event.clone(),
        })
        .unwrap();
        pending_bytes.push(b'\n');
        pending_bytes.extend_from_slice(
            &serde_json::to_vec(&JournalLine {
                ts: feb_ts,
                e: event.clone(),
            })
            .unwrap(),
        );
        pending_bytes.push(b'\n');
        write_private_file_atomic(&pending_path, &pending_bytes).unwrap();

        let mut jan_ledger = MonthlyLedger::new("2026-01".to_string());
        jan_ledger
            .days
            .entry("2026-01-10".to_string())
            .or_default()
            .apply(&event);
        jan_ledger.record_applied_batch(batch_id.clone());
        let jan_path = dir.join("2026-01.json");
        write_private_file_atomic(&jan_path, &serde_json::to_vec(&jan_ledger).unwrap()).unwrap();

        // Corrupt 2026-02.json temporarily so load_days exercises the read-only fallback path.
        let feb_path = dir.join("2026-02.json");
        write_private_file_atomic(&feb_path, b"{corrupt").unwrap();
        let fallback = load_days(&state, Some(jan_day), feb_day).unwrap();
        assert_eq!(fallback.days["2026-01-10"].evidence.captures, 1);
        assert_eq!(fallback.days["2026-02-11"].evidence.captures, 1);
        assert!(pending_path.exists());

        // Remove corrupt 2026-02.json and retry compaction: 2026-01 must skip the already-applied
        // batch while 2026-02 applies it once, and the pending batch file must be deleted.
        std::fs::remove_file(&feb_path).unwrap();
        assert!(compact_blocking(&state).unwrap());
        assert!(!pending_path.exists());
        let jan_after = read_monthly_ledger(&jan_path).unwrap().unwrap();
        let feb_after = read_monthly_ledger(&feb_path).unwrap().unwrap();
        assert_eq!(jan_after.days["2026-01-10"].evidence.captures, 1);
        assert_eq!(feb_after.days["2026-02-11"].evidence.captures, 1);
        assert!(feb_after.has_applied_batch(&batch_id));

        // Simulate crash after both months committed and before pending file removal.
        write_private_file_atomic(&pending_path, &pending_bytes).unwrap();
        assert!(compact_blocking(&state).unwrap());
        assert!(!pending_path.exists());
        let after_retry = load_days(&state, Some(jan_day), feb_day).unwrap();
        assert_eq!(after_retry.days["2026-01-10"].evidence.captures, 1);
        assert_eq!(after_retry.days["2026-02-11"].evidence.captures, 1);

        // Two separate compactions with byte-identical events must each receive distinct batch IDs
        // and both must count.
        append_event_at(&state, event.clone(), jan_ts).unwrap();
        assert!(compact_blocking(&state).unwrap());
        append_event_at(&state, event, jan_ts).unwrap();
        assert!(compact_blocking(&state).unwrap());
        let jan_distinct = read_monthly_ledger(&jan_path).unwrap().unwrap();
        assert_eq!(jan_distinct.days["2026-01-10"].evidence.captures, 3);
        assert_eq!(jan_distinct.applied_journal_batches.len(), 3);

        // Checkpoint list stays bounded.
        let mut bounded = MonthlyLedger::new("2026-03".to_string());
        for i in 0..(super::super::model::MAX_APPLIED_JOURNAL_BATCHES + 10) {
            bounded.record_applied_batch(format!("batch-{i:04}"));
        }
        assert_eq!(
            bounded.applied_journal_batches.len(),
            super::super::model::MAX_APPLIED_JOURNAL_BATCHES
        );
        assert!(!bounded.has_applied_batch("batch-0000"));
        assert!(bounded.has_applied_batch(&format!(
            "batch-{:04}",
            super::super::model::MAX_APPLIED_JOURNAL_BATCHES + 9
        )));

        let _ = std::fs::remove_dir_all(&state);
    }
}
