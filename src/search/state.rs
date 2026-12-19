use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::CredentialProvider;
use crate::context::{
    acquire_private_lock, cleanup_abandoned_atomic_temps, ensure_private_dir,
    write_private_file_atomic_advisory,
};

use super::budget::{read_user_budgets, save_user_budgets, BudgetSnapshot};
use super::{ConcreteProvider, Freshness};

const STATE_FILE_NAME: &str = "search-state.json";
pub(crate) const LOCK_FILE_NAME: &str = "search-state.lock";
pub(crate) const BRAVE_BURST_WINDOW_MS: u64 = 1_100;
const BRAVE_MAX_PACING_WAIT_MS: u64 = 2_500;
const MAX_FUTURE_SLOT_HORIZON_MS: u64 = 5_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderHealthEntry {
    pub last_used_epoch_ms: u64,
    pub cooldown_until_epoch_secs: u64,
    pub month_key: String,
    pub month_requests: u32,
    pub last_error_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_fingerprint: Option<String>,
    /// Last reported remaining credits, decremented locally per dispatch (docs/34).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSnapshot>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub budget_refresh_attempt_epoch_secs: u64,
    /// Set by a quota failure so the next search refreshes the usage endpoint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget_refresh_due: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone)]
pub struct SkippedProvider {
    pub provider: ConcreteProvider,
    pub cooldown_remaining_secs: u64,
    pub last_error_status: Option<u16>,
}

#[derive(Debug, Clone)]
pub enum DispatchDecision {
    Selected {
        provider: ConcreteProvider,
        wait_ms: u64,
        skipped: Vec<SkippedProvider>,
    },
    AllCooledDown {
        skipped: Vec<SkippedProvider>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct FederatedReservation {
    pub selected: Vec<(usize, ConcreteProvider, u64)>,
    pub skipped: Vec<SkippedProvider>,
}

#[derive(Debug, Clone)]
pub(crate) enum DispatchOutcome {
    Success {
        /// Estimated credits this dispatch consumed.
        cost: u64,
        /// Budget reported by the response itself (Brave headers).
        observed: Option<BudgetSnapshot>,
    },
    Failure {
        status: Option<u16>,
        cooldown_secs: u64,
    },
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01 -> (year, month 1..=12, day 1..=31).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Howard Hinnant's days-from-civil algorithm: (year, month 1..=12, day 1..=31) -> days since 1970-01-01.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

pub(crate) fn utc_month_key(epoch_secs: u64) -> String {
    let (year, month, _) = civil_from_days((epoch_secs / 86_400) as i64);
    format!("{year:04}-{month:02}")
}

pub fn format_rfc3339_utc(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

pub(crate) fn exa_start_published_date(freshness: Freshness, now_secs: u64) -> String {
    let delta_secs = match freshness {
        Freshness::Day => 86_400,
        Freshness::Week => 7 * 86_400,
        Freshness::Month => 30 * 86_400,
        Freshness::Year => 365 * 86_400,
    };
    format_rfc3339_utc(now_secs.saturating_sub(delta_secs))
}

/// Parses RFC 9110 `Retry-After` as integer delay-seconds or IMF-fixdate, clamping to `5..=300`s.
pub fn parse_retry_after(header_value: &str, now_secs: u64) -> Option<u64> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.clamp(5, 300));
    }

    let target_secs = crate::policy::page_cache::parse_http_date_unix(trimmed)?;
    let delta = target_secs.saturating_sub(now_secs);
    Some(delta.clamp(5, 300))
}

/// Computes a deterministic, non-reversible truncated SHA-256 hex fingerprint of a secret.
pub(crate) fn key_fingerprint(secret: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, secret.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest.as_ref()[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn is_cooldown_active(
    entry: &ProviderHealthEntry,
    current_fingerprint: Option<&str>,
    now_secs: u64,
) -> bool {
    if entry.cooldown_until_epoch_secs <= now_secs {
        return false;
    }
    if let (Some(stored), Some(current)) = (entry.key_fingerprint.as_deref(), current_fingerprint) {
        if stored != current {
            return false;
        }
    }
    true
}

fn brave_burst_state(entry: Option<&ProviderHealthEntry>, now_ms: u64) -> (bool, u64) {
    let Some(entry) = entry else {
        return (false, 0);
    };
    let last = entry.last_used_epoch_ms;
    if last == 0 {
        return (false, 0);
    }
    // Guard clock rollback while preserving legitimate future slot reservations.
    if last > now_ms.saturating_add(MAX_FUTURE_SLOT_HORIZON_MS) {
        return (false, 0);
    }
    if last > now_ms {
        return (true, last);
    }
    if now_ms.saturating_sub(last) < BRAVE_BURST_WINDOW_MS {
        (true, last)
    } else {
        (false, last)
    }
}

fn record_reservation(
    map: &mut BTreeMap<String, ProviderHealthEntry>,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    slot_ms: u64,
    month_key: &str,
) {
    let entry = map.entry(provider.as_str().to_string()).or_default();
    if entry.month_key != month_key {
        entry.month_key = month_key.to_string();
        entry.month_requests = 0;
    }
    entry.month_requests = entry.month_requests.saturating_add(1);
    entry.last_used_epoch_ms = slot_ms;
    if let (Some(stored), Some(current)) = (entry.key_fingerprint.as_deref(), fingerprint) {
        if stored != current {
            entry.cooldown_until_epoch_secs = 0;
            entry.last_error_status = None;
            // The budget belonged to the previous key's account.
            entry.budget = None;
            entry.budget_refresh_due = true;
        }
    }
    if let Some(fp) = fingerprint {
        entry.key_fingerprint = Some(fp.to_string());
    }
}

pub(crate) async fn reserve_dispatch(
    state_dir: &Path,
    ordered_candidates: Vec<ConcreteProvider>,
    conserve: Vec<ConcreteProvider>,
    fingerprints: BTreeMap<ConcreteProvider, String>,
    timeout_ms: u64,
) -> Result<DispatchDecision> {
    let dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        reserve_dispatch_sync(
            &dir,
            &ordered_candidates,
            &conserve,
            &fingerprints,
            now_epoch_ms(),
            timeout_ms,
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))?
}

/// `conserve` lists budget-conserved providers: a Brave burst never spills onto them, since
/// waiting out Brave's pacing slot (at most about a second) costs less than their credits.
pub fn reserve_dispatch_sync(
    state_dir: &Path,
    ordered_candidates: &[ConcreteProvider],
    conserve: &[ConcreteProvider],
    fingerprints: &BTreeMap<ConcreteProvider, String>,
    now_ms: u64,
    timeout_ms: u64,
) -> Result<DispatchDecision> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);

    let now_secs = now_ms / 1_000;
    let month_key = utc_month_key(now_secs);
    let mut skipped = Vec::new();
    let mut healthy = Vec::new();

    for &provider in ordered_candidates {
        let fp = fingerprints.get(&provider).map(String::as_str);
        if let Some(entry) = map.get(provider.as_str()) {
            if is_cooldown_active(entry, fp, now_secs) {
                skipped.push(SkippedProvider {
                    provider,
                    cooldown_remaining_secs: entry
                        .cooldown_until_epoch_secs
                        .saturating_sub(now_secs),
                    last_error_status: entry.last_error_status,
                });
                continue;
            }
        }
        healthy.push(provider);
    }

    if healthy.is_empty() {
        return Ok(DispatchDecision::AllCooledDown { skipped });
    }

    let (brave_in_burst, brave_prev_ms) = brave_burst_state(map.get("brave"), now_ms);
    let mut selected = healthy[0];
    let mut wait_ms = 0u64;

    if selected == ConcreteProvider::Brave && brave_in_burst {
        // Demote Brave behind any other healthy configured provider (ahead of DuckDuckGo).
        if let Some(&alt) = healthy
            .iter()
            .skip(1)
            .find(|&&p| p != ConcreteProvider::DuckDuckGo && !conserve.contains(&p))
        {
            selected = alt;
        } else {
            // No other healthy provider worth spending on: reserve Brave's next pacing slot.
            let cap = timeout_ms.min(BRAVE_MAX_PACING_WAIT_MS);
            let raw_wait = brave_prev_ms
                .saturating_add(BRAVE_BURST_WINDOW_MS)
                .saturating_sub(now_ms);
            wait_ms = raw_wait.min(cap);
        }
    }

    let slot_ms = now_ms.saturating_add(wait_ms);
    let fp = fingerprints.get(&selected).map(String::as_str);
    record_reservation(&mut map, selected, fp, slot_ms, &month_key);
    save_state_atomic(&path, &map)?;

    Ok(DispatchDecision::Selected {
        provider: selected,
        wait_ms,
        skipped,
    })
}

pub(crate) async fn reserve_explicit(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<String>,
) -> Result<()> {
    let dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        ensure_private_dir(&dir)?;
        let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
        let path = dir.join(STATE_FILE_NAME);
        let mut map = read_state_map(&path);
        let now_ms = now_epoch_ms();
        let month_key = utc_month_key(now_ms / 1_000);
        record_reservation(
            &mut map,
            provider,
            fingerprint.as_deref(),
            now_ms,
            &month_key,
        );
        save_state_atomic(&path, &map)
    })
    .await
    .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))?
}

pub(crate) async fn reserve_federated(
    state_dir: &Path,
    configured: Vec<ConcreteProvider>,
    conserve: Vec<ConcreteProvider>,
    fingerprints: BTreeMap<ConcreteProvider, String>,
    timeout_ms: u64,
) -> Result<FederatedReservation> {
    let dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        reserve_federated_sync(
            &dir,
            &configured,
            &conserve,
            &fingerprints,
            now_epoch_ms(),
            timeout_ms,
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))?
}

fn reserve_federated_sync(
    state_dir: &Path,
    configured: &[ConcreteProvider],
    conserve: &[ConcreteProvider],
    fingerprints: &BTreeMap<ConcreteProvider, String>,
    now_ms: u64,
    timeout_ms: u64,
) -> Result<FederatedReservation> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);

    let now_secs = now_ms / 1_000;
    let month_key = utc_month_key(now_secs);
    let mut skipped = Vec::new();
    let (brave_in_burst, brave_prev_ms) = brave_burst_state(map.get("brave"), now_ms);

    let preferred_order: &[ConcreteProvider] = if brave_in_burst {
        &[
            ConcreteProvider::Tavily,
            ConcreteProvider::Serper,
            ConcreteProvider::Exa,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Searxng,
            ConcreteProvider::Brave,
        ]
    } else {
        &[
            ConcreteProvider::Brave,
            ConcreteProvider::Serper,
            ConcreteProvider::Exa,
            ConcreteProvider::Tavily,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Searxng,
        ]
    };
    // Budget-conserved providers keep their relative order behind the rest (docs/34).
    let mut ordered: Vec<ConcreteProvider> = preferred_order
        .iter()
        .copied()
        .filter(|p| configured.contains(p))
        .collect();
    ordered.sort_by_key(|p| conserve.contains(p));

    let mut chosen = Vec::new();
    for provider in ordered {
        let fp = fingerprints.get(&provider).map(String::as_str);
        if let Some(entry) = map.get(provider.as_str()) {
            if is_cooldown_active(entry, fp, now_secs) {
                skipped.push(SkippedProvider {
                    provider,
                    cooldown_remaining_secs: entry
                        .cooldown_until_epoch_secs
                        .saturating_sub(now_secs),
                    last_error_status: entry.last_error_status,
                });
                continue;
            }
        }
        chosen.push(provider);
        if chosen.len() == 3 {
            break;
        }
    }

    if chosen.is_empty() {
        // 0 configured providers or all configured providers are in cooldown -> degrade to DDG.
        let ddg = ConcreteProvider::DuckDuckGo;
        if let Some(entry) = map.get(ddg.as_str()) {
            if is_cooldown_active(entry, None, now_secs) {
                skipped.push(SkippedProvider {
                    provider: ddg,
                    cooldown_remaining_secs: entry
                        .cooldown_until_epoch_secs
                        .saturating_sub(now_secs),
                    last_error_status: entry.last_error_status,
                });
                return Ok(FederatedReservation {
                    selected: Vec::new(),
                    skipped,
                });
            }
        }
        chosen.push(ddg);
    }

    let mut selected = Vec::with_capacity(chosen.len());
    for (slot, provider) in chosen.into_iter().enumerate() {
        let wait_ms = if provider == ConcreteProvider::Brave && brave_in_burst {
            let cap = timeout_ms.min(BRAVE_MAX_PACING_WAIT_MS);
            brave_prev_ms
                .saturating_add(BRAVE_BURST_WINDOW_MS)
                .saturating_sub(now_ms)
                .min(cap)
        } else {
            0
        };
        let slot_ms = now_ms.saturating_add(wait_ms);
        let fp = fingerprints.get(&provider).map(String::as_str);
        record_reservation(&mut map, provider, fp, slot_ms, &month_key);
        selected.push((slot, provider, wait_ms));
    }

    save_state_atomic(&path, &map)?;
    Ok(FederatedReservation { selected, skipped })
}

pub(crate) async fn record_outcome(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<String>,
    outcome: DispatchOutcome,
) -> Result<()> {
    let dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        record_outcome_sync(
            &dir,
            provider,
            fingerprint.as_deref(),
            outcome,
            now_epoch_secs(),
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))?
}

pub(crate) fn record_outcome_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    outcome: DispatchOutcome,
    now_secs: u64,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);

    let entry = map.entry(provider.as_str().to_string()).or_default();
    let mut spent = 0;
    match outcome {
        DispatchOutcome::Success { cost, observed } => {
            entry.cooldown_until_epoch_secs = 0;
            entry.last_error_status = None;
            match observed {
                Some(snapshot) => entry.budget = Some(snapshot),
                // A header-reporting provider that stopped reporting a monthly cap is uncapped.
                None if entry
                    .budget
                    .as_ref()
                    .is_some_and(|b| b.source == super::budget::BudgetSource::Header) =>
                {
                    entry.budget = None;
                }
                None => {
                    if let Some(budget) = entry.budget.as_mut() {
                        budget.remaining = budget.remaining.saturating_sub(cost);
                    }
                }
            }
            spent = cost;
        }
        DispatchOutcome::Failure {
            status,
            cooldown_secs,
        } => {
            entry.last_error_status = status;
            if cooldown_secs > 0 {
                entry.cooldown_until_epoch_secs = now_secs.saturating_add(cooldown_secs);
            }
            if matches!(status, Some(402 | 432 | 433)) {
                if let Some(budget) = entry.budget.as_mut() {
                    budget.remaining = 0;
                }
                entry.budget_refresh_due = true;
            }
        }
    }
    if let Some(fp) = fingerprint {
        entry.key_fingerprint = Some(fp.to_string());
    }
    save_state_atomic(&path, &map)?;

    if spent > 0 {
        let mut budgets = read_user_budgets(state_dir);
        // A built-in default starts counting spend the first time it is used; the entry stays
        // marked `builtin` until the user declares their own budget.
        super::budget::apply_default_budget(&mut budgets, provider);
        if let Some(user) = budgets.get_mut(provider.as_str()) {
            if user.allowance.is_some() {
                user.record_spend(spent, now_secs);
                save_user_budgets(state_dir, &budgets)?;
            }
        }
    }
    Ok(())
}

/// Stores the result of one usage-endpoint refresh; a failed refresh only records its attempt.
pub(crate) fn record_budget_refresh_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    snapshot: Option<Option<BudgetSnapshot>>,
    now_secs: u64,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);
    let entry = map.entry(provider.as_str().to_string()).or_default();
    entry.budget_refresh_attempt_epoch_secs = now_secs;
    if let Some(snapshot) = snapshot {
        entry.budget = snapshot;
        entry.budget_refresh_due = false;
        if let Some(fp) = fingerprint {
            entry.key_fingerprint = Some(fp.to_string());
        }
    }
    save_state_atomic(&path, &map)
}

/// Unlocked read of every provider's health entry; budgets are advisory, so a concurrent
/// writer's atomic rename is the only consistency needed.
pub(crate) fn read_health_entries(state_dir: &Path) -> BTreeMap<String, ProviderHealthEntry> {
    read_state_map(&state_dir.join(STATE_FILE_NAME))
}

pub fn provider_health_summary(
    state_dir: &Path,
) -> Result<BTreeMap<&'static str, ProviderHealthEntry>> {
    let path = state_dir.join(STATE_FILE_NAME);
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let raw = read_state_map(&path);
    let current_month = utc_month_key(now_epoch_secs());

    let mut summary = BTreeMap::new();
    for provider in ConcreteProvider::ALL {
        let name = provider.as_str();
        if let Some(mut entry) = raw.get(name).cloned() {
            if entry.month_key != current_month {
                entry.month_requests = 0;
            }
            summary.insert(name, entry);
        }
    }
    Ok(summary)
}

pub fn clear_search_state(state_dir: &Path) -> Result<()> {
    if !state_dir.exists() {
        return Ok(());
    }
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    crate::context::remove_private_state_entry(&path)?;
    cleanup_abandoned_atomic_temps(&path);
    super::cache::clear_search_cache(state_dir)?;
    Ok(())
}

pub fn clear_provider_cooldown(state_dir: &Path, provider: CredentialProvider) -> Result<()> {
    if !state_dir.exists() {
        return Ok(());
    }
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    if !path.exists() {
        return Ok(());
    }
    let mut map = read_state_map(&path);
    if let Some(entry) = map.get_mut(provider.as_str()) {
        entry.cooldown_until_epoch_secs = 0;
        entry.last_error_status = None;
        // A stored or removed key may belong to another account: re-learn its budget.
        entry.budget = None;
        entry.budget_refresh_due = true;
        save_state_atomic(&path, &map)?;
    }
    Ok(())
}

fn read_state_map(path: &Path) -> BTreeMap<String, ProviderHealthEntry> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(err) => {
            crate::log::warn!("failed to read search state {}: {}", path.display(), err);
            return BTreeMap::new();
        }
    };
    match serde_json::from_str(&raw) {
        Ok(map) => map,
        Err(err) => {
            crate::log::warn!(
                "search state {} contains corrupted JSON, starting empty: {}",
                path.display(),
                err
            );
            BTreeMap::new()
        }
    }
}

/// `search-state.json` holds cooldowns, pacing slots, counters and credit snapshots: losing
/// the latest write costs at most one stale routing decision, so it skips the full fsync that
/// would otherwise sit on every search's critical path, twice.
fn save_state_atomic(path: &Path, map: &BTreeMap<String, ProviderHealthEntry>) -> Result<()> {
    let payload = serde_json::to_vec_pretty(map)?;
    write_private_file_atomic_advisory(path, &payload)?;
    cleanup_abandoned_atomic_temps(path);
    Ok(())
}

#[test]
fn rotated_key_drops_the_previous_budget_at_reservation() {
    let mut map = BTreeMap::new();
    map.insert(
        "tavily".to_string(),
        ProviderHealthEntry {
            key_fingerprint: Some("old".to_string()),
            budget: Some(BudgetSnapshot {
                remaining: 0,
                limit: Some(1_000),
                cycle_start_epoch_secs: None,
                cycle_end_epoch_secs: None,
                source: super::budget::BudgetSource::UsageEndpoint,
                observed_at_epoch_secs: 1,
            }),
            ..ProviderHealthEntry::default()
        },
    );
    record_reservation(
        &mut map,
        ConcreteProvider::Tavily,
        Some("old"),
        5,
        "2026-12",
    );
    assert!(map["tavily"].budget.is_some());
    record_reservation(
        &mut map,
        ConcreteProvider::Tavily,
        Some("new"),
        6,
        "2026-12",
    );
    assert!(map["tavily"].budget.is_none());
    assert!(map["tavily"].budget_refresh_due);
}
