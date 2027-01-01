use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::CredentialProvider;
use crate::fs_private::{
    acquire_private_lock, acquire_private_lock_shared, cleanup_abandoned_atomic_temps,
    ensure_private_dir, read_generation_file, remove_private_state_entry,
    write_private_file_atomic, write_private_file_atomic_advisory,
};

use super::budget::BudgetSnapshot;
use super::{ConcreteProvider, Freshness};

const STATE_FILE_NAME: &str = "search-state.json";
pub(crate) const LOCK_FILE_NAME: &str = "search-state.lock";
pub(crate) const SEARCH_GEN_NAME: &str = "search-state.gen";
pub(crate) const BRAVE_BURST_WINDOW_MS: u64 = 1_100;
const BRAVE_MAX_PACING_WAIT_MS: u64 = 2_500;
const MAX_FUTURE_SLOT_HORIZON_MS: u64 = 5_000;

// Serialize every advisory field, including cleared maps and zeroes, so
// each known value replaces its previous version when retaining extensions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderHealthEntry {
    pub last_used_epoch_ms: u64,
    pub cooldown_until_epoch_secs: u64,
    pub month_key: String,
    pub month_requests: u32,
    pub last_error_status: Option<u16>,
    pub key_fingerprint: Option<String>,
    /// Projected from the authoritative account for status callers. Disposable
    /// health saves do not publish a second copy of financial data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSnapshot>,
    /// When the usage endpoint may be asked again, by key fingerprint.
    pub budget_refresh_after: BTreeMap<String, u64>,
    /// When a quota error last asked for a new report. Older refreshes do not answer it.
    pub budget_refresh_requested_epoch_ms: u64,
    /// Monotonic per-provider reservation sequence assigned at dispatch time.
    pub last_reservation_seq: u64,
    /// Highest reservation sequence whose outcome updated cooldown or error state.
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
            self.budget = None;
            self.budget_refresh_after.remove(previous);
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
        generation: u64,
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
    pub generation: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct OutcomeTarget<'a> {
    pub provider: ConcreteProvider,
    pub fingerprint: Option<&'a str>,
    pub reservation_seq: Option<u64>,
    pub generation: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct RefreshRequest<'a> {
    pub(super) fence: super::credits::RefreshFence,
    pub provider: ConcreteProvider,
    pub key: &'a str,
    pub observed_fingerprint: Option<&'a str>,
    pub generation: u64,
    pub started_ms: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct FederatedReservation {
    pub selected: Vec<ProviderReservation>,
    pub skipped: Vec<SkippedProvider>,
}

#[derive(Debug, Clone)]
pub(crate) enum DispatchOutcome {
    Success,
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
    let generation = current_search_generation(state_dir)?;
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
        generation,
        skipped,
    })
}

pub(crate) fn reserve_explicit_sync(
    state_dir: &Path,
    provider: ConcreteProvider,
    fingerprint: Option<&str>,
    now_ms: u64,
) -> Result<(u64, u64)> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let generation = current_search_generation(state_dir)?;
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);
    let month_key = utc_month_key(now_ms / 1_000);
    let seq = record_reservation(&mut map, provider, fingerprint, now_ms, &month_key);
    save_state_atomic(&path, &map)?;
    Ok((seq, generation))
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
    let generation = current_search_generation(state_dir)?;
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
            ConcreteProvider::Parallel,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Searxng,
            ConcreteProvider::Brave,
        ]
    } else {
        &[
            ConcreteProvider::Brave,
            ConcreteProvider::Serper,
            ConcreteProvider::Exa,
            ConcreteProvider::Parallel,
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
            generation,
        });
    }

    save_state_atomic(&path, &map)?;
    Ok(FederatedReservation { selected, skipped })
}

pub(super) fn is_quota_error(status: Option<u16>) -> bool {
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
    let target = OutcomeTarget {
        provider,
        fingerprint,
        reservation_seq: None,
        generation: None,
    };
    record_outcome_with_seq_sync(state_dir, &target, outcome, now_secs)
}

pub(crate) fn record_outcome_with_seq_sync(
    state_dir: &Path,
    target: &OutcomeTarget<'_>,
    outcome: DispatchOutcome,
    now_secs: u64,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    if let Some(expected_gen) = target.generation {
        if current_search_generation(state_dir)? != expected_gen {
            return Ok(());
        }
    }
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);

    let entry = map.entry(target.provider.as_str().to_string()).or_default();
    // Only the newest outcome may change disposable cooldown state.
    // Credit settlement is independent of ordering, rotation and clear.
    if let Some(seq) = target.reservation_seq {
        if entry.key_fingerprint.as_deref() != target.fingerprint || seq <= entry.last_outcome_seq {
            return Ok(());
        }
        entry.last_outcome_seq = seq;
    } else {
        entry.adopt_key(target.fingerprint);
    }
    match outcome {
        DispatchOutcome::Success => {
            entry.cooldown_until_epoch_secs = 0;
            entry.last_error_status = None;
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
                // Repeats of the same error bring no news and must not ask every time.
                if !known {
                    entry.budget_refresh_requested_epoch_ms = now_epoch_ms();
                    if let Some(key) = target.fingerprint {
                        entry.budget_refresh_after.remove(key);
                    }
                }
            }
        }
    }
    save_state_atomic(&path, &map)
}

/// How one usage-endpoint refresh ended.
#[derive(Debug, Clone)]
pub(crate) enum RefreshOutcome {
    Reported(Option<BudgetSnapshot>),
    Failed,
    /// No answer by the time limit, or by the time the search was done waiting.
    Unanswered,
}

/// Stores the result of one usage-endpoint refresh bound to the `(generation, key_fingerprint)`
/// observed when it was scheduled. Only a report replaces what is known about the provider:
/// the key of a refresh that brought none can be stale.
pub(crate) fn record_budget_refresh_sync(
    state_dir: &Path,
    req: &RefreshRequest<'_>,
    outcome: RefreshOutcome,
    now_secs: u64,
) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    if current_search_generation(state_dir)? != req.generation {
        return Ok(());
    }
    let path = state_dir.join(STATE_FILE_NAME);
    let mut map = read_state_map(&path);
    let current_fp = map
        .get(req.provider.as_str())
        .and_then(|e| e.key_fingerprint.as_deref());
    // Reject late refreshes from a superseded key while permitting first-time adoption
    // (observed == None && current == None) and intentional rotation from the observed key.
    if current_fp != req.observed_fingerprint && current_fp != Some(req.key) {
        return Ok(());
    }
    let entry = map.entry(req.provider.as_str().to_string()).or_default();
    if entry.key_fingerprint.as_deref() == Some(req.key)
        && (req.started_ms..=now_epoch_ms()).contains(&entry.budget_refresh_requested_epoch_ms)
    {
        return Ok(());
    }
    let wait_secs = match outcome {
        RefreshOutcome::Reported(snapshot) => {
            entry.adopt_key(Some(req.key));
            let wait = super::budget::refresh_wait_secs(snapshot.as_ref(), now_secs);
            if let Some(snapshot) = snapshot {
                super::credits::record_report_locked(
                    state_dir,
                    req.provider,
                    req.key,
                    req.fence,
                    snapshot,
                )?;
            }
            wait
        }
        RefreshOutcome::Failed => super::budget::REFRESH_TTL_SECS,
        RefreshOutcome::Unanswered => super::budget::UNANSWERED_RETRY_SECS,
    };
    entry
        .budget_refresh_after
        .retain(|_, after| *after > now_secs);
    entry
        .budget_refresh_after
        .insert(req.key.to_string(), now_secs.saturating_add(wait_secs));
    save_state_atomic(&path, &map)
}

pub(super) fn current_search_generation(state_dir: &Path) -> Result<u64> {
    read_generation_file(&state_dir.join(SEARCH_GEN_NAME))
}

#[cfg(test)]
pub(crate) fn read_health_entries(state_dir: &Path) -> BTreeMap<String, ProviderHealthEntry> {
    read_state_map(&state_dir.join(STATE_FILE_NAME))
}

pub fn provider_health_summary(
    state_dir: &Path,
) -> Result<BTreeMap<&'static str, ProviderHealthEntry>> {
    Ok(read_health_snapshot(state_dir)?.health)
}

pub(super) struct HealthSnapshot {
    pub generation: u64,
    pub health: BTreeMap<&'static str, ProviderHealthEntry>,
    pub config: super::BudgetConfig,
}

/// Capture scheduling, active key and the credit revision together. Readers
/// on a cold directory need no lock file until the first writer arrives.
pub(super) fn read_health_snapshot(state_dir: &Path) -> Result<HealthSnapshot> {
    let path = state_dir.join(STATE_FILE_NAME);
    let _lock = (path.try_exists()? || state_dir.join(SEARCH_GEN_NAME).try_exists()?)
        .then(|| acquire_private_lock_shared(&state_dir.join(LOCK_FILE_NAME)))
        .transpose()?;
    let generation = current_search_generation(state_dir)?;
    let config = super::read_budget_config_strict(state_dir)?;
    let mut raw = read_state_map(&path);
    let current_month = utc_month_key(now_epoch_secs());
    let mut summary = BTreeMap::new();
    for provider in ConcreteProvider::ALL {
        let name = provider.as_str();
        if let Some(mut entry) = raw.remove(name) {
            if entry.month_key != current_month {
                entry.month_requests = 0;
            }
            entry.budget = entry
                .key_fingerprint
                .as_deref()
                .and_then(|key| config.book.report(name, key))
                .cloned();
            summary.insert(name, entry);
        }
    }
    Ok(HealthSnapshot {
        generation,
        health: summary,
        config,
    })
}

pub fn clear_search_state(state_dir: &Path) -> Result<()> {
    if !state_dir.exists() {
        return Ok(());
    }
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    super::before_health_write(state_dir)?;
    let gen_path = state_dir.join(SEARCH_GEN_NAME);
    let next_gen = read_generation_file(&gen_path)?
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("search generation exhausted"))?;
    write_private_file_atomic(&gen_path, format!("{next_gen}\n").as_bytes())?;
    cleanup_abandoned_atomic_temps(&gen_path);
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
        // A stored or removed key may belong to another account: ask again.
        entry.budget_refresh_after.clear();
        save_state_atomic(&path, &map)?;
    }
    Ok(())
}

fn read_state_map(path: &Path) -> BTreeMap<String, ProviderHealthEntry> {
    let raw = match super::migration::read_health(path) {
        Ok(Some(s)) => s,
        Ok(None) => return BTreeMap::new(),
        Err(err) => {
            crate::log::warn!("failed to read search state {}: {}", path.display(), err);
            return BTreeMap::new();
        }
    };
    match super::budget::decode_unique_map::<ProviderHealthEntry>(&raw) {
        Ok(mut map) => {
            // Migration independently verifies any older report before a write.
            for entry in map.values_mut() {
                entry.budget = None;
            }
            map
        }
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

/// Only cooldowns, pacing slots and counters are advisory. A crash can lose
/// the latest routing hint without changing the durable credit book.
fn save_state_atomic(path: &Path, map: &BTreeMap<String, ProviderHealthEntry>) -> Result<()> {
    use crate::json_fields::object;
    let previous = super::before_health_write(path.parent().expect("search state has a parent"))?;
    let mut entries = previous
        .as_deref()
        .map(object)
        .transpose()?
        .unwrap_or_default();
    for (name, current) in map {
        if !ConcreteProvider::ALL.iter().any(|p| p.as_str() == name) {
            continue;
        }
        let mut fields = entries
            .get(name)
            .map(|e| object(e.get().as_bytes()))
            .transpose()?
            .unwrap_or_default();
        fields.extend(object(&serde_json::to_vec(current)?)?);
        // An account balance belongs exclusively to the credit book.
        fields.remove("budget");
        entries.insert(name.clone(), serde_json::value::to_raw_value(&fields)?);
    }
    let payload = serde_json::to_vec(&entries)?;
    anyhow::ensure!(
        payload.len() <= super::migration::MAX_HEALTH,
        "search state exceeds size limit"
    );
    write_private_file_atomic_advisory(path, &payload)?;
    cleanup_abandoned_atomic_temps(path);
    Ok(())
}

#[cfg(test)]
mod refresh_tests {
    use super::super::budget::{needs_refresh, read_user_budgets, BudgetSource};
    use super::*;

    #[test]
    fn ordinary_health_updates_preserve_future_fields_after_migration() {
        let state = crate::test_state::TempStateDir::new();
        let path = state.write_private_file(
            STATE_FILE_NAME,
            r#"{
            "brave":{"key_fingerprint":"01abcdef23456789",
                "budget":{"remaining":0,"limit":10,"source":"header","observed_at_epoch_secs":100},
                "future":[ 1e999, -0.00, 1208925819614629174706299 ]},
            "other":{"counter":1208925819614629174706300}}"#,
        );
        super::super::migrate_session(state.path(), true).unwrap();
        for _ in 0..2 {
            reserve_explicit_sync(
                state.path(),
                ConcreteProvider::Brave,
                Some("01abcdef23456789"),
                1_000,
            )
            .unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(saved.contains("[ 1e999, -0.00, 1208925819614629174706299 ]"));
            assert!(saved.contains("1208925819614629174706300"));
            assert!(!saved.contains(r#""budget":"#));
        }
        assert_eq!(
            read_health_entries(state.path())["brave"].last_reservation_seq,
            2
        );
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
    const K: &str = "feedface00000001";
    const ONE: &str = "feedface00000002";
    const TWO: &str = "feedface00000003";
    const KEY_A: &str = "feedface00000004";
    const KEY_B: &str = "feedface00000005";

    struct State(std::path::PathBuf);

    impl State {
        fn new(name: &str) -> Self {
            let dir = format!("/tmp/pleb-t-{}-{name}", std::process::id());
            Self(std::path::PathBuf::from(dir))
        }

        fn entry(&self) -> ProviderHealthEntry {
            provider_health_summary(&self.0)
                .unwrap()
                .remove("tavily")
                .unwrap()
        }

        /// Seconds from `now` until `key` may ask again.
        fn wait(&self, key: &str, now: u64) -> u64 {
            let entries = read_health_entries(&self.0);
            (0..=super::super::budget::EXHAUSTED_REFRESH_TTL_SECS)
                .find(|wait| needs_refresh(entries.get("tavily"), key, now + wait))
                .unwrap()
        }

        fn refresh(&self, key: &str, outcome: RefreshOutcome, now: u64) {
            self.refresh_begun(key, now_epoch_ms() + 1, outcome, now);
        }

        fn refresh_begun(&self, key: &str, started_ms: u64, outcome: RefreshOutcome, now: u64) {
            let HealthSnapshot {
                generation,
                health: entries,
                config,
            } = read_health_snapshot(&self.0).unwrap();
            let observed = entries
                .get("tavily")
                .and_then(|e| e.key_fingerprint.as_deref());
            let req = RefreshRequest {
                fence: config.fence(TAVILY, key),
                provider: TAVILY,
                key,
                observed_fingerprint: observed,
                generation,
                started_ms,
            };
            record_budget_refresh_sync(&self.0, &req, outcome, now).unwrap();
        }

        fn dispatch(&self, key: &str, status: u16, now: u64) {
            let outcome = match status {
                200 => DispatchOutcome::Success,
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

    #[tokio::test]
    async fn counted_spend_keeps_the_declared_budget_and_policy() {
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
        let work = crate::runtime::BackgroundWork::default();
        let admission = super::super::providers::Admission {
            check: &super::super::DispatchCheck::uncacheable(&state.0),
            dir: &state.0,
            policy: Some(BudgetPolicy::Ignore),
            work: &work,
            commits: None,
            dispatched: None,
        };
        for _ in 0..3 {
            let hold = super::super::credits::Active::begin(admission, TAVILY, K.into(), 1)
                .await
                .unwrap();
            hold.charged(None).await.unwrap();
            state.dispatch(K, 200, now_epoch_secs());
        }
        let budget = &read_user_budgets(&state.0).unwrap()["tavily"];
        assert_eq!((budget.allowance, budget.spent), (Some(50), 3));
        assert_eq!(saved_policy(&state.0).unwrap(), BudgetPolicy::FreeOnly);
    }

    #[test]
    fn a_failed_refresh_waits_an_hour_and_an_unanswered_one_five_minutes() {
        let state = State::new("rf-wait");
        let now = days_from_civil(2027, 1, 15) as u64 * 86_400;
        assert_eq!(state.wait(K, now), 0);
        for (outcome, wait) in [
            (RefreshOutcome::Unanswered, 300),
            (RefreshOutcome::Failed, 3_600),
            (RefreshOutcome::Unanswered, 300),
            (reported(500, now), 3_600),
            (reported(5, now), 900),
            (reported(0, now), 21_600),
        ] {
            state.refresh(K, outcome, now);
            assert_eq!(state.wait(K, now), wait);
        }
        // A clock that was set back does not postpone the refresh.
        assert!(needs_refresh(Some(&state.entry()), K, now - 10));
    }

    #[tokio::test]
    async fn a_new_quota_error_forces_one_refresh_that_older_ones_do_not_answer() {
        let state = State::new("rf-quota");
        let now = now_epoch_secs();
        let before = now_epoch_ms();
        state.refresh(K, reported(400, now), now);
        state.dispatch(K, 200, now);
        let work = crate::runtime::BackgroundWork::default();
        let admission = super::super::providers::Admission {
            check: &super::super::DispatchCheck::uncacheable(&state.0),
            dir: &state.0,
            policy: None,
            work: &work,
            commits: None,
            dispatched: None,
        };
        let hold = super::super::credits::Active::begin(admission, TAVILY, K.into(), 1)
            .await
            .unwrap();
        hold.quota_denied().await.unwrap();
        state.dispatch(K, 432, now);
        for outcome in [
            reported(400, now),
            RefreshOutcome::Failed,
            RefreshOutcome::Unanswered,
        ] {
            state.refresh_begun(K, before, outcome, now);
            assert_eq!(state.wait(K, now), 0);
            assert_eq!(state.entry().budget.unwrap().remaining, 0);
        }
        state.refresh(K, RefreshOutcome::Unanswered, now);
        assert_eq!(state.wait(K, now), 300);
        // The same error again is no news.
        state.dispatch(K, 432, now);
        assert_eq!(state.wait(K, now), 300);
        state.dispatch(K, 200, now);
        state.dispatch(K, 432, now);
        assert_eq!(state.wait(K, now), 0);
    }

    #[test]
    fn a_saved_key_is_asked_about_at_once() {
        let state = State::new("rf-saved");
        let now = now_epoch_secs();
        state.refresh(K, reported(5, now), now);
        clear_provider_cooldown(&state.0, CredentialProvider::Tavily).unwrap();
        assert_eq!(state.wait(K, now), 0);
    }

    #[test]
    fn each_key_keeps_its_own_schedule_and_only_a_report_changes_the_stored_key() {
        let state = State::new("rf-keys");
        let now = days_from_civil(2027, 1, 15) as u64 * 86_400;
        state.refresh(ONE, reported(5, now), now);
        state.dispatch(ONE, 432, now);
        state.refresh(ONE, reported(0, now), now);
        for (outcome, wait) in [
            (RefreshOutcome::Unanswered, 300),
            (RefreshOutcome::Failed, 3_600),
        ] {
            state.refresh(TWO, outcome, now);
            assert_eq!(
                (state.wait(ONE, now), state.wait(TWO, now)),
                (super::super::budget::EXHAUSTED_REFRESH_TTL_SECS, wait)
            );
            let entry = state.entry();
            assert!(entry.cooldown_until_epoch_secs > now && entry.budget.is_some());
            assert_eq!(entry.last_error_status, Some(432));
            assert_eq!(entry.key_fingerprint.as_deref(), Some(ONE));
        }
        // Both keys fail or stay silent: neither resets the other.
        state.refresh(ONE, RefreshOutcome::Failed, now);
        assert_eq!((state.wait(ONE, now), state.wait(TWO, now)), (3_600, 3_600));

        state.refresh(TWO, reported(900, now), now);
        let entry = state.entry();
        assert_eq!(entry.cooldown_until_epoch_secs, 0);
        assert_eq!(entry.key_fingerprint.as_deref(), Some(TWO));
        assert_eq!(entry.budget.unwrap().remaining, 900);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.0.join(STATE_FILE_NAME)).unwrap()).unwrap();
        assert!(raw["tavily"].get("budget").is_none());
        // The first key asks again if it is restored.
        assert_eq!((state.wait(ONE, now), state.wait(TWO, now)), (0, 3_600));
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
        // then slower req1 succeeds. The later cooldown stays intact.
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
            &OutcomeTarget {
                provider: TAVILY,
                fingerprint: Some("key-1"),
                reservation_seq: Some(seq2),
                generation: None,
            },
            DispatchOutcome::Failure {
                status: Some(429),
                cooldown_secs: 120,
            },
            now,
        )
        .unwrap();
        record_outcome_with_seq_sync(
            &state.0,
            &OutcomeTarget {
                provider: TAVILY,
                fingerprint: Some("key-1"),
                reservation_seq: Some(seq1),
                generation: None,
            },
            DispatchOutcome::Success,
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
                reserve_explicit_sync(&state.0, TAVILY, Some("key-1"), now_ms + 2)
                    .unwrap()
                    .0
            }
        };
        let _new_seq = reserve_explicit_sync(&state.0, TAVILY, Some("key-2"), now_ms + 3).unwrap();

        record_outcome_with_seq_sync(
            &state.0,
            &OutcomeTarget {
                provider: TAVILY,
                fingerprint: Some("key-1"),
                reservation_seq: Some(old_seq),
                generation: None,
            },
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

    #[test]
    fn out_of_order_health_updates_keep_newer_outcome_and_do_not_move_credits() {
        let state = State::new("f03-ooo");
        // A current installation has an accounting book before publishing any header.
        super::super::budget::set_saved_policy(&state.0, Default::default()).unwrap();
        let now = now_epoch_secs();
        let now_ms = now * 1_000;
        let (seq_a, gen_a) =
            reserve_explicit_sync(&state.0, ConcreteProvider::Exa, Some("exa-k"), now_ms).unwrap();
        let (seq_b, gen_b) =
            reserve_explicit_sync(&state.0, ConcreteProvider::Exa, Some("exa-k"), now_ms + 1)
                .unwrap();
        assert_eq!(gen_a, gen_b);
        assert!(seq_b > seq_a);

        record_outcome_with_seq_sync(
            &state.0,
            &OutcomeTarget {
                provider: ConcreteProvider::Exa,
                fingerprint: Some("exa-k"),
                reservation_seq: Some(seq_b),
                generation: Some(gen_b),
            },
            DispatchOutcome::Success,
            now,
        )
        .unwrap();
        record_outcome_with_seq_sync(
            &state.0,
            &OutcomeTarget {
                provider: ConcreteProvider::Exa,
                fingerprint: Some("exa-k"),
                reservation_seq: Some(seq_a),
                generation: Some(gen_a),
            },
            DispatchOutcome::Success,
            now,
        )
        .unwrap();
        // Replaying an already-settled sequence must not double-count spend.
        record_outcome_with_seq_sync(
            &state.0,
            &OutcomeTarget {
                provider: ConcreteProvider::Exa,
                fingerprint: Some("exa-k"),
                reservation_seq: Some(seq_a),
                generation: Some(gen_a),
            },
            DispatchOutcome::Success,
            now,
        )
        .unwrap();

        let exa = read_health_entries(&state.0).remove("exa").unwrap();
        assert_eq!(exa.last_outcome_seq, seq_b);
        assert!(exa.budget.is_none());
        assert!(read_user_budgets(&state.0).unwrap().is_empty());
    }

    #[test]
    fn stale_generation_after_clear_cannot_overwrite_new_health_or_spend() {
        let state = State::new("f06-gen");
        let now = now_epoch_secs();
        let now_ms = now * 1_000;
        let mut old_seq = 0;
        let mut old_gen = 0;
        for offset in 0..5 {
            let (seq, gen) = reserve_explicit_sync(
                &state.0,
                ConcreteProvider::Exa,
                Some("exa-k"),
                now_ms + offset,
            )
            .unwrap();
            old_seq = seq;
            old_gen = gen;
        }
        assert_eq!(old_seq, 5);
        clear_search_state(&state.0).unwrap();

        let (new_seq, new_gen) =
            reserve_explicit_sync(&state.0, ConcreteProvider::Exa, Some("exa-k"), now_ms + 10)
                .unwrap();
        assert_eq!(new_gen, old_gen + 1);
        assert_eq!(new_seq, 1);

        record_outcome_with_seq_sync(
            &state.0,
            &OutcomeTarget {
                provider: ConcreteProvider::Exa,
                fingerprint: Some("exa-k"),
                reservation_seq: Some(old_seq),
                generation: Some(old_gen),
            },
            DispatchOutcome::Success,
            now,
        )
        .unwrap();
        let exa = read_health_entries(&state.0).remove("exa").unwrap();
        assert_eq!(exa.last_outcome_seq, 0);
        assert_eq!(exa.last_reservation_seq, 1);
        assert!(!read_user_budgets(&state.0).unwrap().contains_key("exa"));

        let stale_req = RefreshRequest {
            fence: Default::default(),
            provider: TAVILY,
            key: "tavily-k",
            observed_fingerprint: None,
            generation: old_gen,
            started_ms: now_ms,
        };
        record_budget_refresh_sync(&state.0, &stale_req, reported(10, now), now).unwrap();
        assert!(!read_health_entries(&state.0).contains_key("tavily"));
    }

    #[test]
    fn late_usage_refresh_cannot_restore_superseded_key() {
        for start_with_key_a in [false, true] {
            let state = State::new(if start_with_key_a {
                "f07-rot-a"
            } else {
                "f07-rot-none"
            });
            let now = now_epoch_secs();
            if start_with_key_a {
                state.refresh(KEY_A, reported(500, now), now);
            }
            let HealthSnapshot {
                generation,
                health: entries,
                ..
            } = read_health_snapshot(&state.0).unwrap();
            let observed = entries
                .get("tavily")
                .and_then(|e| e.key_fingerprint.as_deref())
                .map(str::to_owned);

            // Key B becomes active with its own health and budget report while refresh A is in flight.
            let (_, _) = reserve_explicit_sync(&state.0, TAVILY, Some(KEY_B), now * 1_000).unwrap();
            let snap_b = BudgetSnapshot {
                remaining: 888,
                limit: Some(1_000),
                cycle_start_epoch_secs: None,
                cycle_end_epoch_secs: None,
                source: BudgetSource::UsageEndpoint,
                observed_at_epoch_secs: now + 1,
            };
            record_budget_refresh_sync(
                &state.0,
                &RefreshRequest {
                    fence: Default::default(),
                    provider: TAVILY,
                    key: KEY_B,
                    observed_fingerprint: Some(KEY_B),
                    generation,
                    started_ms: now * 1_000 + 1,
                },
                RefreshOutcome::Reported(Some(snap_b.clone())),
                now,
            )
            .unwrap();
            state.dispatch(KEY_B, 429, now);

            // Late refresh for A arrives and must not adopt A or clear B's cooldown/budget.
            record_budget_refresh_sync(
                &state.0,
                &RefreshRequest {
                    fence: Default::default(),
                    provider: TAVILY,
                    key: KEY_A,
                    observed_fingerprint: observed.as_deref(),
                    generation,
                    started_ms: now * 1_000,
                },
                reported(123, now),
                now,
            )
            .unwrap();

            let entry = state.entry();
            assert_eq!(entry.key_fingerprint.as_deref(), Some(KEY_B));
            assert_eq!(entry.budget, Some(snap_b));
            assert_eq!(entry.last_error_status, Some(429));
            assert!(is_cooldown_active(&entry, Some(KEY_B), now));
        }
    }
}
