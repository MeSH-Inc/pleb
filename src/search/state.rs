use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::CredentialProvider;
use crate::fs_private::{
    acquire_private_lock, cleanup_abandoned_atomic_temps, ensure_private_dir,
    is_zero_u64 as is_zero, remove_private_state_entry, write_private_file_atomic_advisory,
};

use super::budget::{read_budget_config, save_spend_config, BudgetSnapshot};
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
    /// When the usage endpoint may be asked again, by key fingerprint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub budget_refresh_after: BTreeMap<String, u64>,
    /// When a quota error last asked for a new report. Older refreshes do not answer it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub budget_refresh_requested_epoch_ms: u64,
    /// Monotonic per-provider reservation sequence assigned at dispatch time.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_reservation_seq: u64,
    /// Highest reservation sequence whose outcome updated cooldown, error, or budget state.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_outcome_seq: u64,
}

impl ProviderHealthEntry {
    /// Remembers the key in use. A different key drops the previous account's budget and errors.
    fn adopt_key(&mut self, fingerprint: Option<&str>) {
        let Some(current) = fingerprint else { return };
        if let Some(previous) = self
            .key_fingerprint
            .as_deref()
            .filter(|key| *key != current)
        {
            self.cooldown_until_epoch_secs = 0;
            self.last_error_status = None;
            self.last_outcome_seq = 0;
            if self.budget.take().is_some() {
                // Its report is gone, so that key has to ask again when it returns.
                self.budget_refresh_after.remove(previous);
            }
        }
        self.key_fingerprint = Some(current.to_string());
    }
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
        reservation_seq: u64,
        skipped: Vec<SkippedProvider>,
    },
    AllCooledDown {
        skipped: Vec<SkippedProvider>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderReservation {
    pub slot: usize,
    pub provider: ConcreteProvider,
    pub fingerprint: Option<String>,
    pub wait_ms: u64,
    pub reservation_seq: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct FederatedReservation {
    pub selected: Vec<ProviderReservation>,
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

pub use crate::calendar::{
    civil_from_days, days_from_civil, format_rfc3339_utc, now_unix_secs as now_epoch_secs,
};

pub(crate) fn utc_month_key(epoch_secs: u64) -> String {
    let (year, month, _) = civil_from_days((epoch_secs / 86_400) as i64);
    format!("{year:04}-{month:02}")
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

    let target_secs = crate::calendar::parse_http_date_unix(trimmed)?;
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
) -> u64 {
    let entry = map.entry(provider.as_str().to_string()).or_default();
    if entry.month_key != month_key {
        entry.month_key = month_key.to_string();
        entry.month_requests = 0;
    }
    entry.month_requests = entry.month_requests.saturating_add(1);
    entry.last_used_epoch_ms = slot_ms;
    entry.adopt_key(fingerprint);
    entry.last_reservation_seq = entry.last_reservation_seq.saturating_add(1);
    entry.last_reservation_seq
}

/// `conserve` lists budget-conserved providers: a Brave burst never spills onto them, since
/// waiting out Brave's pacing slot (at most about a second) costs less than their credits.
pub fn reserve_dispatch_with_seq_sync(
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
    let seq = record_reservation(&mut map, selected, fp, slot_ms, &month_key);
    save_state_atomic(&path, &map)?;

    Ok(DispatchDecision::Selected {
        provider: selected,
        wait_ms,
        reservation_seq: seq,
        skipped,
    })
}

pub(crate) fn reserve_explicit_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    now_ms: u64,
) -> Result<u64> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);
    let month_key = utc_month_key(now_ms / 1_000);
    let seq = record_reservation(&mut map, provider, fingerprint, now_ms, &month_key);
    save_state_atomic(&path, &map)?;
    Ok(seq)
}

pub(crate) fn reserve_federated_sync(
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
        let fingerprint = fingerprints.get(&provider).cloned();
        let seq = record_reservation(
            &mut map,
            provider,
            fingerprint.as_deref(),
            slot_ms,
            &month_key,
        );
        selected.push(ProviderReservation {
            slot,
            provider,
            fingerprint,
            wait_ms,
            reservation_seq: seq,
        });
    }

    save_state_atomic(&path, &map)?;
    Ok(FederatedReservation { selected, skipped })
}

fn is_quota_error(status: Option<u16>) -> bool {
    matches!(status, Some(402 | 432 | 433))
}

#[cfg(test)]
pub(crate) fn record_outcome_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    outcome: DispatchOutcome,
    now_secs: u64,
) -> Result<()> {
    record_outcome_with_seq_sync(state_dir, provider, fingerprint, None, outcome, now_secs)
}

pub(crate) fn record_outcome_with_seq_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    reservation_seq: Option<u64>,
    outcome: DispatchOutcome,
    now_secs: u64,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);

    let entry = map.entry(provider.as_str().to_string()).or_default();
    if let Some(seq) = reservation_seq {
        // Never let a late outcome from a rotated/cleared key re-adopt the old key
        // or wipe a newer cooldown/budget update from a higher reservation sequence.
        if entry.key_fingerprint.as_deref() != fingerprint {
            return Ok(());
        }
        if seq < entry.last_outcome_seq {
            return Ok(());
        }
        entry.last_outcome_seq = seq;
    } else {
        entry.adopt_key(fingerprint);
    }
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
            let known = is_quota_error(entry.last_error_status);
            entry.last_error_status = status;
            if cooldown_secs > 0 {
                entry.cooldown_until_epoch_secs = now_secs.saturating_add(cooldown_secs);
            }
            if is_quota_error(status) {
                if let Some(budget) = entry.budget.as_mut() {
                    budget.remaining = 0;
                }
                // Repeats of the same error bring no news and must not ask every time.
                if !known {
                    entry.budget_refresh_requested_epoch_ms = now_epoch_ms();
                    if let Some(key) = fingerprint {
                        entry.budget_refresh_after.remove(key);
                    }
                }
            }
        }
    }
    save_state_atomic(&path, &map)?;

    if spent > 0 {
        let mut config = read_budget_config(state_dir);
        // A built-in default starts counting spend the first time it is used; the entry stays
        // marked `builtin` until the user declares their own budget.
        super::budget::apply_default_budget(&mut config.providers, provider);
        if let Some(user) = config.providers.get_mut(provider.as_str()) {
            if user.allowance.is_some() {
                user.record_spend(spent, now_secs);
                save_spend_config(state_dir, &config)?;
            }
        }
    }
    Ok(())
}

/// How one usage-endpoint refresh ended.
#[derive(Debug, Clone)]
pub(crate) enum RefreshOutcome {
    Reported(Option<BudgetSnapshot>),
    Failed,
    /// No answer by the time limit, or by the time the search was done waiting.
    Unanswered,
}

/// Stores the result of one usage-endpoint refresh that began at `started_ms`. Only a report
/// replaces what is known about the provider: the key of a refresh that brought none can be stale.
pub(crate) fn record_budget_refresh_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    key: &str,
    started_ms: u64,
    outcome: RefreshOutcome,
    now_secs: u64,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);
    let entry = map.entry(provider.as_str().to_string()).or_default();
    if entry.key_fingerprint.as_deref() == Some(key)
        && (started_ms..=now_epoch_ms()).contains(&entry.budget_refresh_requested_epoch_ms)
    {
        return Ok(());
    }
    let wait_secs = match outcome {
        RefreshOutcome::Reported(snapshot) => {
            entry.adopt_key(Some(key));
            entry.budget = snapshot;
            super::budget::REFRESH_TTL_SECS
        }
        RefreshOutcome::Failed => super::budget::REFRESH_TTL_SECS,
        RefreshOutcome::Unanswered => super::budget::UNANSWERED_RETRY_SECS,
    };
    entry
        .budget_refresh_after
        .retain(|_, after| *after > now_secs);
    entry
        .budget_refresh_after
        .insert(key.to_string(), now_secs.saturating_add(wait_secs));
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
    remove_private_state_entry(&path)?;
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
        entry.budget_refresh_after.clear();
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

#[cfg(test)]
mod refresh_tests {
    use super::super::budget::{needs_refresh, read_user_budgets, BudgetSource};
    use super::*;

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
                    source: super::super::budget::BudgetSource::UsageEndpoint,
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
        assert!(super::super::budget::needs_refresh(
            map.get("tavily"),
            "old",
            6
        ));
        assert!(super::super::budget::needs_refresh(
            map.get("tavily"),
            "new",
            6
        ));
    }

    const TAVILY: ConcreteProvider = ConcreteProvider::Tavily;

    struct State(std::path::PathBuf);

    impl State {
        fn new(name: &str) -> Self {
            let dir = format!("/tmp/pleb-t-{}-{name}", std::process::id());
            Self(std::path::PathBuf::from(dir))
        }

        fn entry(&self) -> ProviderHealthEntry {
            read_health_entries(&self.0).remove("tavily").unwrap()
        }

        /// Seconds from `now` until `key` may ask again.
        fn wait(&self, key: &str, now: u64) -> u64 {
            let entries = read_health_entries(&self.0);
            (0..=3_600)
                .find(|wait| needs_refresh(entries.get("tavily"), key, now + wait))
                .unwrap()
        }

        fn refresh(&self, key: &str, outcome: RefreshOutcome, now: u64) {
            self.refresh_begun(key, now_epoch_ms() + 1, outcome, now);
        }

        fn refresh_begun(&self, key: &str, started_ms: u64, outcome: RefreshOutcome, now: u64) {
            record_budget_refresh_sync(&self.0, TAVILY, key, started_ms, outcome, now).unwrap();
        }

        fn dispatch(&self, key: &str, status: u16, now: u64) {
            let outcome = match status {
                200 => DispatchOutcome::Success {
                    cost: 1,
                    observed: None,
                },
                _ => DispatchOutcome::Failure {
                    status: Some(status),
                    cooldown_secs: 86_400,
                },
            };
            record_outcome_sync(&self.0, TAVILY, Some(key), outcome, now).unwrap();
        }
    }

    impl Drop for State {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn reported(remaining: u64, now: u64) -> RefreshOutcome {
        RefreshOutcome::Reported(Some(BudgetSnapshot {
            remaining,
            limit: Some(1_000),
            cycle_start_epoch_secs: None,
            cycle_end_epoch_secs: None,
            source: BudgetSource::UsageEndpoint,
            observed_at_epoch_secs: now,
        }))
    }

    #[test]
    fn counted_spend_keeps_the_declared_budget_and_policy() {
        use super::super::budget::{
            declare_user_budget, saved_policy, set_saved_policy, AllowancePeriod,
            BudgetDeclaration, BudgetPolicy,
        };
        let state = State::new("spend");
        let declared = BudgetDeclaration::Allowance {
            credits: 50,
            period: AllowancePeriod::Monthly,
        };
        declare_user_budget(&state.0, "tavily", declared).unwrap();
        set_saved_policy(&state.0, BudgetPolicy::FreeOnly).unwrap();
        for _ in 0..3 {
            state.dispatch("k", 200, now_epoch_secs());
        }
        let budget = &read_user_budgets(&state.0)["tavily"];
        assert_eq!((budget.allowance, budget.spent), (Some(50), 3));
        assert_eq!(saved_policy(&state.0), BudgetPolicy::FreeOnly);
    }

    #[test]
    fn a_failed_refresh_waits_an_hour_and_an_unanswered_one_five_minutes() {
        let state = State::new("rf-wait");
        let now = now_epoch_secs();
        assert_eq!(state.wait("k", now), 0);
        for (outcome, wait) in [
            (RefreshOutcome::Unanswered, 300),
            (RefreshOutcome::Failed, 3_600),
            (RefreshOutcome::Unanswered, 300),
            (reported(5, now), 3_600),
        ] {
            state.refresh("k", outcome, now);
            assert_eq!(state.wait("k", now), wait);
        }
        // A clock that was set back does not postpone the refresh.
        assert!(needs_refresh(Some(&state.entry()), "k", now - 10));
    }

    #[test]
    fn a_new_quota_error_forces_one_refresh_that_older_ones_do_not_answer() {
        let state = State::new("rf-quota");
        let now = now_epoch_secs();
        let before = now_epoch_ms();
        state.refresh("k", reported(400, now), now);
        state.dispatch("k", 200, now);
        state.dispatch("k", 432, now);
        for outcome in [
            reported(400, now),
            RefreshOutcome::Failed,
            RefreshOutcome::Unanswered,
        ] {
            state.refresh_begun("k", before, outcome, now);
            assert_eq!(state.wait("k", now), 0);
            assert_eq!(state.entry().budget.unwrap().remaining, 0);
        }
        state.refresh("k", RefreshOutcome::Unanswered, now);
        assert_eq!(state.wait("k", now), 300);
        // The same error again is no news.
        state.dispatch("k", 432, now);
        assert_eq!(state.wait("k", now), 300);
        state.dispatch("k", 200, now);
        state.dispatch("k", 432, now);
        assert_eq!(state.wait("k", now), 0);
    }

    #[test]
    fn a_saved_key_is_asked_about_at_once() {
        let state = State::new("rf-saved");
        let now = now_epoch_secs();
        state.refresh("k", reported(5, now), now);
        clear_provider_cooldown(&state.0, CredentialProvider::Tavily).unwrap();
        assert_eq!(state.wait("k", now), 0);
    }

    #[test]
    fn each_key_keeps_its_own_schedule_and_only_a_report_changes_the_stored_key() {
        let state = State::new("rf-keys");
        let now = now_epoch_secs();
        state.refresh("one", reported(5, now), now);
        state.dispatch("one", 432, now);
        state.refresh("one", reported(0, now), now);
        for (outcome, wait) in [
            (RefreshOutcome::Unanswered, 300),
            (RefreshOutcome::Failed, 3_600),
        ] {
            state.refresh("two", outcome, now);
            assert_eq!(
                (state.wait("one", now), state.wait("two", now)),
                (3_600, wait)
            );
            let entry = state.entry();
            assert!(entry.cooldown_until_epoch_secs > now && entry.budget.is_some());
            assert_eq!(entry.last_error_status, Some(432));
            assert_eq!(entry.key_fingerprint.as_deref(), Some("one"));
        }
        // Both keys fail or stay silent: neither resets the other.
        state.refresh("one", RefreshOutcome::Failed, now);
        assert_eq!(
            (state.wait("one", now), state.wait("two", now)),
            (3_600, 3_600)
        );

        state.refresh("two", reported(900, now), now);
        let entry = state.entry();
        assert_eq!(entry.cooldown_until_epoch_secs, 0);
        assert_eq!(entry.key_fingerprint.as_deref(), Some("two"));
        // The first key's report was replaced, so it asks again.
        assert_eq!((state.wait("one", now), state.wait("two", now)), (0, 3_600));
    }

    #[test]
    fn stale_outcome_and_rotated_key_never_corrupt_active_state_or_cooldown() {
        let state = State::new("conc31");
        let now = now_epoch_secs();
        let now_ms = now * 1_000;
        let mut fps_k1 = BTreeMap::new();
        fps_k1.insert(TAVILY, "key-1".to_string());
        let mut fps_k2 = BTreeMap::new();
        fps_k2.insert(TAVILY, "key-2".to_string());

        // (a) Same key: req1 starts (seq 1), req2 starts (seq 2), req2 fails with cooldown,
        // then slower req1 succeeds with an older header budget -> cooldown and budget stay intact.
        let DispatchDecision::Selected {
            reservation_seq: seq1,
            ..
        } = reserve_dispatch_with_seq_sync(&state.0, &[TAVILY], &[], &fps_k1, now_ms, 5_000)
            .unwrap()
        else {
            panic!("expected Selected");
        };
        let DispatchDecision::Selected {
            reservation_seq: seq2,
            ..
        } = reserve_dispatch_with_seq_sync(&state.0, &[TAVILY], &[], &fps_k1, now_ms + 1, 5_000)
            .unwrap()
        else {
            panic!("expected Selected");
        };
        assert!(seq2 > seq1);

        record_outcome_with_seq_sync(
            &state.0,
            TAVILY,
            Some("key-1"),
            Some(seq2),
            DispatchOutcome::Failure {
                status: Some(429),
                cooldown_secs: 120,
            },
            now,
        )
        .unwrap();
        record_outcome_with_seq_sync(
            &state.0,
            TAVILY,
            Some("key-1"),
            Some(seq1),
            DispatchOutcome::Success {
                cost: 1,
                observed: Some(BudgetSnapshot {
                    remaining: 999,
                    limit: Some(1_000),
                    cycle_start_epoch_secs: None,
                    cycle_end_epoch_secs: None,
                    source: BudgetSource::Header,
                    observed_at_epoch_secs: now,
                }),
            },
            now,
        )
        .unwrap();
        let entry = state.entry();
        assert!(is_cooldown_active(&entry, Some("key-1"), now));
        assert_eq!(entry.last_error_status, Some(429));
        assert!(entry.budget.is_none());

        // (b) Key rotation: req1 starts on key-1 (seq 3), key rotates to key-2 (seq 4),
        // then late req1 failure/success from key-1 is ignored without adopting key-1.
        // key-1 is cooled down, so reserve_explicit simulates in-flight rotation.
        let old_seq = match reserve_dispatch_with_seq_sync(
            &state.0,
            &[TAVILY],
            &[],
            &fps_k1,
            now_ms + 2,
            5_000,
        )
        .unwrap()
        {
            DispatchDecision::Selected {
                reservation_seq, ..
            } => reservation_seq,
            DispatchDecision::AllCooledDown { .. } => {
                reserve_explicit_sync(&state.0, TAVILY, Some("key-1"), now_ms + 2).unwrap()
            }
        };
        let _new_seq = reserve_explicit_sync(&state.0, TAVILY, Some("key-2"), now_ms + 3).unwrap();

        record_outcome_with_seq_sync(
            &state.0,
            TAVILY,
            Some("key-1"),
            Some(old_seq),
            DispatchOutcome::Failure {
                status: Some(432),
                cooldown_secs: 86_400,
            },
            now,
        )
        .unwrap();
        let entry = state.entry();
        assert_eq!(entry.key_fingerprint.as_deref(), Some("key-2"));
        assert_eq!(entry.cooldown_until_epoch_secs, 0);
        assert_eq!(entry.last_error_status, None);
        assert!(entry.budget.is_none());
    }
}
