//! Metered search admission and user-visible status. The versioned budget file
//! contains both declarations and the durable accounting book. Cooldown and
//! refresh scheduling in search-state.json are disposable.

use anyhow::{bail, Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use crate::fs_private::{
    acquire_private_lock, cleanup_abandoned_atomic_temps, ensure_private_dir,
    write_private_file_atomic,
};
use crate::runtime::RuntimeContext;
use crate::transport::http1::header::CONTENT_TYPE;

use super::state::{
    days_from_civil, now_epoch_secs, utc_month_key, ProviderHealthEntry, RefreshOutcome,
    LOCK_FILE_NAME,
};
use super::{ConcreteProvider, SearchOptions};

const BUDGETS_FILE_NAME: &str = "search-credits.json";
/// Reported snapshots are refreshed at most this often when healthy (> 20% headroom).
pub(crate) const REFRESH_TTL_SECS: u64 = 3_600;
/// Shorter refresh cadence when remaining credits are low (<= 20% of limit or over pace).
pub(crate) const LOW_HEADROOM_REFRESH_TTL_SECS: u64 = 900;
/// Longer backoff when a provider reports zero remaining credits, capped at known rollover boundaries.
pub(crate) const EXHAUSTED_REFRESH_TTL_SECS: u64 = 21_600;
/// Upper bound on one usage-endpoint request.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);
/// Slack before a cyclic allowance counts as over pace.
const PACE_SLACK: f64 = 0.15;
/// Assumed cycle length when only the cycle end is known (Brave headers).
const ASSUMED_CYCLE_SECS: u64 = 30 * 86_400;
const TAVILY_USAGE_ENDPOINT: &str = "https://api.tavily.com/usage";
const FIRECRAWL_USAGE_ENDPOINT: &str = "https://api.firecrawl.dev/v2/team/credit-usage";
const MAX_USAGE_RESPONSE_BYTES: usize = 64 * 1024;

/// How `auto` and `federated` search weigh remaining provider credits.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize, JsonSchema,
)]
pub enum BudgetPolicy {
    // Skip exhausted providers and move over-pace, one-time, or paid pools behind the rest.
    #[default]
    #[value(name = "balanced")]
    #[serde(rename = "balanced")]
    Balanced,
    // Use only unmetered providers and free allowances with known remaining credits.
    #[value(name = "free-only")]
    #[serde(rename = "free-only")]
    FreeOnly,
    // Keep the fixed intent order; budgets are still recorded.
    #[value(name = "ignore")]
    #[serde(rename = "ignore")]
    Ignore,
}

impl BudgetPolicy {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::FreeOnly => "free-only",
            Self::Ignore => "ignore",
        }
    }
}

/// Where a budget figure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSource {
    Header,
    UsageEndpoint,
    /// A historic or partial observation can constrain a grant but cannot
    /// establish positive headroom on its own.
    Ceiling,
    User,
    NeedsRedeclaration,
    /// pleb's built-in assumption about the provider's free tier; nothing was declared.
    Default,
}

/// Remaining credits as last reported by the provider, decremented locally per dispatch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSnapshot {
    pub remaining: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_start_epoch_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_end_epoch_secs: Option<u64>,
    pub source: BudgetSource,
    pub observed_at_epoch_secs: u64,
}

impl BudgetSnapshot {
    /// Firecrawl is the only provider with both cycle bounds. Its end is
    /// stored at the first whole second certainly outside the cycle. An
    /// older report cannot prove which side of the change its last second
    /// belongs to. A fresh report observed in that second *can* (see below).
    pub(super) fn may_straddle_reset(&self, second: u64) -> bool {
        self.cycle_start_epoch_secs.is_some()
            && self.observed_at_epoch_secs < second
            && self.cycle_end_epoch_secs.and_then(|end| end.checked_sub(1)) == Some(second)
    }

    pub(super) fn valid_for(&self, provider: ConcreteProvider) -> bool {
        let undated = self.cycle_start_epoch_secs.is_none() && self.cycle_end_epoch_secs.is_none();
        let origin = match (provider, self.source) {
            (ConcreteProvider::Brave, BudgetSource::Header) => {
                self.limit.is_some_and(|n| n > 0) && self.cycle_start_epoch_secs.is_none()
            }
            (ConcreteProvider::Tavily, BudgetSource::UsageEndpoint) => {
                undated && self.limit.is_some()
            }
            (ConcreteProvider::Firecrawl, BudgetSource::UsageEndpoint) => {
                self.cycle_start_epoch_secs.is_some() == self.cycle_end_epoch_secs.is_some()
            }
            (
                ConcreteProvider::Brave | ConcreteProvider::Tavily | ConcreteProvider::Firecrawl,
                BudgetSource::Ceiling,
            ) => undated,
            _ => false,
        };
        origin
            && self.limit.is_none_or(|limit| self.remaining <= limit)
            && self.observed_at_epoch_secs < super::credits::YEAR_10000
            && self
                .cycle_start_epoch_secs
                .is_none_or(|t| t <= self.observed_at_epoch_secs)
            && self
                .cycle_end_epoch_secs
                .is_none_or(|t| t > self.observed_at_epoch_secs && t <= super::credits::YEAR_10000)
    }
}

/// Period of a user-declared allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowancePeriod {
    /// Resets at the start of each UTC month.
    Monthly,
    /// A one-time pool, spent down until redeclared.
    Once,
}

/// Always present on the wire. Losing the provenance of an estimate must
/// never turn it into authority to spend a user's credits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantOrigin {
    #[default]
    Declared,
    Builtin,
    /// A pre-upgrade writer may have overwritten the original declaration.
    NeedsRedeclaration,
}

/// One entry of `search-credits.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<AllowancePeriod>,
    pub paid: bool,
    pub free: bool,
    pub declared_at_epoch_secs: u64,
    /// Credits spent in `spent_period_key`.
    pub spent: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub spent_period_key: String,
    pub origin: GrantOrigin,
}

/// Exa's free tier: $10 of credits each month, reset on the 1st and not carried over. A search
/// with highlights for up to 10 results bills $4 per 1,000 requests as `lite` (pleb's default)
/// and $7 as `auto`, so the grant covers 2,500 or 1,428 requests. A one-time onboarding bonus
/// or promo credits are extra; declare them with `pleb auth budget exa`.
pub const EXA_FREE_MONTHLY_CENTS: u64 = 1_000;

/// Requests the monthly free grant covers at the search type pleb is sending.
pub fn exa_free_monthly_requests() -> u64 {
    let price_per_1k_cents = match super::providers::exa_search_type() {
        "auto" => 700,
        _ => 400,
    };
    EXA_FREE_MONTHLY_CENTS * 1_000 / price_per_1k_cents
}

/// Parallel's recurring free tier: $5 of credits each month with a payment card on file,
/// expiring at month end. One credit equals $0.001 (1 `fast`/`turbo` search of up to 10 results,
/// 5 credits for `basic`/`advanced`, plus 1 credit per additional result beyond 10), so the
/// recurring allowance is 5,000 credits/month. New accounts also receive one-time signup credits
/// (e.g. $20 = 20,000 credits); declare them or confirm free-only eligibility with
/// `pleb auth budget parallel`.
pub const PARALLEL_FREE_MONTHLY_CENTS: u64 = 500;
pub const PARALLEL_FREE_MONTHLY_CREDITS: u64 = PARALLEL_FREE_MONTHLY_CENTS * 10;

/// What pleb assumes about a provider's credits when the user declared nothing and the
/// provider does not report them: Serper's free credits are a one-time signup pool of unknown
/// remaining size, so they are conserved; Exa's and Parallel's renew monthly, so they are paced.
pub(crate) fn default_budget(provider: ConcreteProvider) -> Option<UserBudget> {
    match provider {
        ConcreteProvider::Serper => Some(UserBudget {
            period: Some(AllowancePeriod::Once),
            origin: GrantOrigin::Builtin,
            ..UserBudget::default()
        }),
        ConcreteProvider::Exa => Some(UserBudget {
            allowance: Some(exa_free_monthly_requests()),
            period: Some(AllowancePeriod::Monthly),
            origin: GrantOrigin::Builtin,
            ..UserBudget::default()
        }),
        ConcreteProvider::Parallel => Some(UserBudget {
            allowance: Some(PARALLEL_FREE_MONTHLY_CREDITS),
            period: Some(AllowancePeriod::Monthly),
            origin: GrantOrigin::Builtin,
            ..UserBudget::default()
        }),
        _ => None,
    }
}

/// Adds the built-in default for a provider with no declaration, and keeps a stored default's
/// allowance and period current (they follow pleb's version and the Exa search type) while
/// leaving its recorded spend alone.
pub(crate) fn apply_default_budget(
    budgets: &mut BTreeMap<String, UserBudget>,
    provider: ConcreteProvider,
) {
    let Some(default) = default_budget(provider) else {
        return;
    };
    let entry = budgets
        .entry(provider.as_str().to_string())
        .or_insert_with(|| default.clone());
    if entry.origin == GrantOrigin::Builtin {
        entry.allowance = default.allowance;
        entry.period = default.period;
    }
}

impl UserBudget {
    pub(super) fn period_key(&self, now_secs: u64) -> String {
        match self.period {
            Some(AllowancePeriod::Monthly) => utc_month_key(now_secs),
            Some(AllowancePeriod::Once) => format!("once:{}", self.declared_at_epoch_secs),
            None => String::new(),
        }
    }

    pub(super) fn remaining(&self, now_secs: u64) -> Option<u64> {
        if self.origin == GrantOrigin::NeedsRedeclaration {
            return Some(0);
        }
        let key = self.period_key(now_secs);
        if self.period == Some(AllowancePeriod::Monthly) && self.spent_period_key > key {
            // Rolling the clock back cannot recharge a prior month.
            return self.allowance.map(|_| 0);
        }
        let spent = if self.spent_period_key == key {
            self.spent
        } else {
            0
        };
        Some(self.allowance?.saturating_sub(spent))
    }

    pub(crate) fn record_spend(&mut self, credits: u64, now_secs: u64) {
        if self.allowance.is_none() {
            return;
        }
        let key = self.period_key(now_secs);
        // A late December reply must never re-open a spent January grant.
        if self.period == Some(AllowancePeriod::Monthly) && self.spent_period_key > key {
            return;
        }
        if self.spent_period_key != key {
            self.spent_period_key = key;
            self.spent = 0;
        }
        self.spent = self.spent.saturating_add(credits);
    }
}

/// Where a provider stands against its credits for routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStanding {
    Unmetered,
    OnPace,
    Unknown,
    Conserve,
    Exhausted,
}

/// Budget view reported by `pleb auth status`, `pleb status`, and `pleb_status`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetStatus {
    pub standing: BudgetStanding,
    /// A declared quantity or a complete, matching provider observation.
    pub balance_known: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_end_epoch_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<BudgetSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at_epoch_secs: Option<u64>,
    pub paid: bool,
    pub free: bool,
    /// Confirmed local debits in this grant (or on the active account).
    pub spent: u64,
    /// Attempts whose charge has not been resolved.
    pub reserved: u64,
}

pub(crate) fn parallel_estimated_cost(limit: usize, mode: &str) -> u64 {
    let base = match mode {
        "basic" | "advanced" => 5,
        _ => 1,
    };
    let capped_limit = limit.clamp(1, 20) as u64;
    base + capped_limit.saturating_sub(10)
}

/// Estimated credits one search with these options consumes.
pub(crate) fn estimated_cost(
    provider: ConcreteProvider,
    limit: usize,
    options: &SearchOptions,
) -> u64 {
    match provider {
        ConcreteProvider::Brave | ConcreteProvider::Exa => 1,
        ConcreteProvider::Tavily => 1 + u64::from(options.extra_snippets),
        ConcreteProvider::Serper => 1 + u64::from(limit > 10),
        ConcreteProvider::Firecrawl => 2 * (limit.max(1) as u64).div_ceil(10),
        ConcreteProvider::Parallel => {
            parallel_estimated_cost(limit, super::providers::parallel_search_mode())
        }
        ConcreteProvider::Searxng | ConcreteProvider::DuckDuckGo => 0,
    }
}

fn surcharge_note_for_mode(
    provider: ConcreteProvider,
    requested_limit: usize,
    estimated_credits: u64,
    options: &SearchOptions,
    parallel_mode: &str,
) -> Option<String> {
    if requested_limit <= 10 || estimated_credits == 0 {
        return None;
    }
    let (label, base) = match provider {
        ConcreteProvider::Parallel => ("Parallel", parallel_estimated_cost(10, parallel_mode)),
        ConcreteProvider::Serper => ("Serper", estimated_cost(provider, 10, options)),
        ConcreteProvider::Firecrawl => ("Firecrawl", estimated_cost(provider, 10, options)),
        _ => return None,
    };
    if estimated_credits <= base {
        return None;
    }
    let unit = if estimated_credits == 1 {
        "credit"
    } else {
        "credits"
    };
    Some(format!(
        "limit={requested_limit} estimated at {estimated_credits} {label} {unit} (limit<=10 estimated at {base})"
    ))
}

/// Formats a surcharge note when an uncached search at `requested_limit > 10` is estimated to
/// cost more than the base `limit <= 10` tier for `provider`.
pub(crate) fn surcharge_note(
    provider: ConcreteProvider,
    requested_limit: usize,
    estimated_credits: u64,
    options: &SearchOptions,
) -> Option<String> {
    surcharge_note_for_mode(
        provider,
        requested_limit,
        estimated_credits,
        options,
        super::providers::parallel_search_mode(),
    )
}

pub(crate) const fn is_metered(provider: ConcreteProvider) -> bool {
    !matches!(
        provider,
        ConcreteProvider::Searxng | ConcreteProvider::DuckDuckGo
    )
}

/// Providers whose remaining credits can be fetched from a usage endpoint.
pub(crate) const fn reports_usage(provider: ConcreteProvider) -> bool {
    matches!(
        provider,
        ConcreteProvider::Tavily | ConcreteProvider::Firecrawl
    )
}

/// A snapshot is usable while its key matches and its cycle has not ended.
pub(crate) fn current_snapshot<'a>(
    entry: &'a ProviderHealthEntry,
    fingerprint: Option<&str>,
    now_secs: u64,
) -> Option<&'a BudgetSnapshot> {
    let snapshot = entry.budget.as_ref()?;
    if let (Some(stored), Some(current)) = (entry.key_fingerprint.as_deref(), fingerprint) {
        if stored != current {
            return None;
        }
    }
    // Age is a reason to refresh, never proof of a reset.
    snapshot
        .cycle_end_epoch_secs
        .is_none_or(|end| now_secs < end)
        .then_some(snapshot)
}

pub(super) fn utc_month_bounds(now_secs: u64) -> (u64, u64) {
    let (year, month, _) = super::state::civil_from_days((now_secs / 86_400) as i64);
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    (
        days_from_civil(year, month, 1) as u64 * 86_400,
        days_from_civil(next_year, next_month, 1) as u64 * 86_400,
    )
}

/// True when `remaining/limit` trails the time left in the cycle by more than the slack.
fn over_pace(remaining: u64, limit: u64, start: u64, end: u64, now_secs: u64) -> bool {
    if limit == 0 || end <= start {
        return false;
    }
    let time_left = end.saturating_sub(now_secs).min(end - start) as f64 / (end - start) as f64;
    let credit_left = remaining.min(limit) as f64 / limit as f64;
    credit_left + PACE_SLACK < time_left
}

/// Standing of one provider, plus its status view (None when nothing is known).
pub(crate) fn evaluate(
    provider: ConcreteProvider,
    entry: Option<&ProviderHealthEntry>,
    user: Option<&UserBudget>,
    fingerprint: Option<&str>,
    cost: u64,
    now_secs: u64,
) -> (BudgetStanding, Option<BudgetStatus>) {
    if !is_metered(provider) {
        return (BudgetStanding::Unmetered, None);
    }
    let (paid, snapshot) = (
        user.is_some_and(|u| u.paid),
        entry.and_then(|e| current_snapshot(e, fingerprint, now_secs)),
    );
    let free = user.is_some_and(|u| u.free && !u.paid);
    let balance_known = user
        .is_some_and(|u| u.origin == GrantOrigin::Declared && u.allowance.is_some())
        || snapshot.is_some_and(|s| {
            matches!(s.source, BudgetSource::Header | BudgetSource::UsageEndpoint)
                && !s.may_straddle_reset(now_secs)
        });
    let spent = user
        .filter(|u| u.spent_period_key == u.period_key(now_secs))
        .map_or(0, |u| u.spent);
    // Every applicable limit is binding. A built-in estimate is only a fallback.
    let snapshot = snapshot.filter(|s| {
        !user.is_some_and(|u| {
            u.origin != GrantOrigin::Builtin
                && u.remaining(now_secs).is_some_and(|n| n <= s.remaining)
        })
    });
    let user_source = |u: &UserBudget| match u.origin {
        GrantOrigin::Declared => BudgetSource::User,
        GrantOrigin::Builtin => BudgetSource::Default,
        GrantOrigin::NeedsRedeclaration => BudgetSource::NeedsRedeclaration,
    };
    let (remaining, limit, bounds, source, observed, one_time) = if let Some(s) = snapshot {
        let bounds = match (s.cycle_start_epoch_secs, s.cycle_end_epoch_secs) {
            (Some(start), Some(end)) => Some((start, end)),
            (None, Some(end)) => Some((end.saturating_sub(ASSUMED_CYCLE_SECS), end)),
            // No cycle reported (Tavily bills from the subscription date, not the calendar
            // month): pacing against UTC month bounds would misjudge it, so skip pacing.
            _ => None,
        };
        (
            Some(s.remaining),
            s.limit,
            bounds,
            Some(s.source),
            Some(s.observed_at_epoch_secs),
            false,
        )
    } else if let Some(u) = user.filter(|u| u.allowance.is_some()) {
        let once = u.period == Some(AllowancePeriod::Once);
        let blocked = u.origin == GrantOrigin::NeedsRedeclaration;
        (
            u.remaining(now_secs),
            u.allowance.filter(|_| !blocked),
            (!once && !blocked).then(|| utc_month_bounds(now_secs)),
            Some(user_source(u)),
            None,
            once,
        )
    } else {
        // A one-time pool of unknown size cannot be refilled, so it is conserved like a paid one.
        let conserve = paid || user.is_some_and(|u| u.period == Some(AllowancePeriod::Once));
        let standing = if conserve {
            BudgetStanding::Conserve
        } else {
            BudgetStanding::Unknown
        };
        return (
            standing,
            (conserve || free).then_some(BudgetStatus {
                standing,
                balance_known: false,
                remaining: None,
                limit: None,
                cycle_end_epoch_secs: None,
                source: user.map(user_source),
                observed_at_epoch_secs: None,
                paid,
                free,
                spent,
                reserved: 0,
            }),
        );
    };

    let remaining_value = remaining.unwrap_or(0);
    let standing = if remaining_value < cost.max(1) {
        BudgetStanding::Exhausted
    } else if paid || one_time {
        BudgetStanding::Conserve
    } else {
        match (limit, bounds) {
            (Some(limit), Some((start, end)))
                if over_pace(remaining_value, limit, start, end, now_secs) =>
            {
                BudgetStanding::Conserve
            }
            // A built-in default is pleb's guess, not an observed balance: it may slow a
            // provider that runs ahead of pace, but never moves it ahead of the intent order.
            _ if !balance_known => BudgetStanding::Unknown,
            _ => BudgetStanding::OnPace,
        }
    };
    let status = BudgetStatus {
        standing,
        balance_known,
        remaining,
        limit,
        cycle_end_epoch_secs: (!one_time).then(|| bounds.map(|(_, end)| end)).flatten(),
        source,
        observed_at_epoch_secs: observed,
        paid,
        free,
        spent,
        reserved: 0,
    };
    (standing, Some(status))
}

/// A provider removed from routing by its budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BudgetSkip {
    pub provider: ConcreteProvider,
    pub reason: String,
}

/// Result of ranking providers under a [`BudgetPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BudgetPlan {
    pub ranked: Vec<ConcreteProvider>,
    pub skipped: Vec<BudgetSkip>,
    pub conserve: Vec<ConcreteProvider>,
}

impl BudgetPlan {
    pub(crate) fn passthrough(order: &[ConcreteProvider]) -> Self {
        Self {
            ranked: order.to_vec(),
            skipped: Vec::new(),
            conserve: Vec::new(),
        }
    }
}

pub(super) fn free_refusal(status: Option<&BudgetStatus>, paid: bool) -> Option<&'static str> {
    if paid || status.is_some_and(|s| s.paid) {
        return Some("budget policy free-only: credits are paid");
    }
    if !status.is_some_and(|s| s.remaining.is_some() && s.balance_known) {
        return Some("budget policy free-only: remaining credits unknown");
    }
    if !status.is_some_and(|s| s.free) {
        return Some("budget policy free-only: confirm the allowance with --free");
    }
    None
}

/// Reorders `order` (intent order, DuckDuckGo last) under `policy`.
pub(crate) fn rank(
    order: &[ConcreteProvider],
    standings: &BTreeMap<ConcreteProvider, (BudgetStanding, bool)>,
    policy: BudgetPolicy,
    now_secs: u64,
    statuses: &BTreeMap<ConcreteProvider, BudgetStatus>,
) -> BudgetPlan {
    if policy == BudgetPolicy::Ignore {
        return BudgetPlan::passthrough(order);
    }
    // Providers with known headroom come first, then those whose credits cannot be seen (a
    // metered Brave plan, a key not yet refreshed, an Exa free-tier default), then those to
    // conserve (including Serper's one-time signup pool). Within a tier the intent order holds.
    let (mut first, mut unknown, mut later, mut last, mut skipped) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for &provider in order {
        if provider == ConcreteProvider::DuckDuckGo {
            last.push(provider);
            continue;
        }
        let (standing, paid) = standings
            .get(&provider)
            .copied()
            .unwrap_or((BudgetStanding::Unknown, false));
        let skip_reason = match standing {
            BudgetStanding::Exhausted => Some(format!(
                "budget exhausted{}",
                statuses
                    .get(&provider)
                    .and_then(|s| s.cycle_end_epoch_secs)
                    .map(|end| format!(", resets in {}s", end.saturating_sub(now_secs)))
                    .unwrap_or_default()
            )),
            _ if policy == BudgetPolicy::FreeOnly && is_metered(provider) => {
                free_refusal(statuses.get(&provider), paid).map(str::to_owned)
            }
            _ => None,
        };
        if let Some(reason) = skip_reason {
            skipped.push(BudgetSkip { provider, reason });
        } else {
            match standing {
                BudgetStanding::Conserve => later.push(provider),
                BudgetStanding::Unknown => unknown.push(provider),
                _ => first.push(provider),
            }
        }
    }
    let conserve = later.clone();
    first.extend(unknown);
    first.extend(later);
    first.extend(last);
    BudgetPlan {
        ranked: first,
        skipped,
        conserve,
    }
}

/// Brave reports `<per-second>, <per-month>` in its `X-RateLimit-*` headers.
pub(crate) fn parse_brave_rate_headers(
    limit: Option<&str>,
    remaining: Option<&str>,
    reset: Option<&str>,
    now_secs: u64,
) -> Option<BudgetSnapshot> {
    fn month_value(raw: &str) -> Option<u64> {
        let (second, month) = raw.split_once(',')?;
        second.trim().parse::<u64>().ok()?;
        month.trim().parse().ok()
    }
    let remaining = month_value(remaining?)?;
    let limit = month_value(limit?)?;
    // A monthly limit of zero indicates an uncapped plan. Contradictory
    // values and invalid reset times cannot prove an allowance.
    if limit == 0 || remaining > limit {
        return None;
    }
    let end = match reset {
        Some(raw) => Some(now_secs.checked_add(month_value(raw)?)?),
        None => None,
    };
    let snapshot = BudgetSnapshot {
        remaining,
        limit: Some(limit),
        cycle_start_epoch_secs: None,
        cycle_end_epoch_secs: end,
        source: BudgetSource::Header,
        observed_at_epoch_secs: now_secs,
    };
    snapshot
        .valid_for(ConcreteProvider::Brave)
        .then_some(snapshot)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TavilyUsage {
    key: Option<Record<TavilyUsageCounts>>,
    account: Option<Record<TavilyAccountUsage>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TavilyUsageCounts {
    usage: Option<u64>,
    // Explicit null means no separate key limit. An omitted limit cannot
    // establish that the account-wide grant is the only constraint.
    #[serde(deserialize_with = "key_limit")]
    limit: Option<Option<u64>>,
}

fn key_limit<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> std::result::Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(decoder).map(Some)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TavilyAccountUsage {
    plan_usage: Option<u64>,
    plan_limit: Option<u64>,
}

/// Remaining plan credits from Tavily `/usage`, capped by the key's own limit.
pub(crate) fn parse_tavily_usage(body: &str, now_secs: u64) -> Result<Option<BudgetSnapshot>> {
    let Record(usage): Record<TavilyUsage> =
        serde_json::from_str(body).context("tavily usage is not JSON")?;
    // An absent object or limit does not mean unlimited. A complete
    // single scope still provides an upper bound, even if the other is
    // unknown. Only an explicit null key limit waives that constraint.
    let account = usage.account.map(|Record(a)| a).unwrap_or_default();
    let key = usage.key.map(|Record(k)| k).unwrap_or_default();
    let plan = account.plan_limit.zip(account.plan_usage);
    let key_limit = key.limit.flatten();
    let (limit, remaining, complete) = match (plan, key_limit.zip(key.usage)) {
        (Some((pl, pu)), Some((kl, ku))) => {
            (pl, pl.saturating_sub(pu).min(kl.saturating_sub(ku)), true)
        }
        (Some((l, u)), None) => (
            l,
            l.saturating_sub(u).min(key_limit.unwrap_or(u64::MAX)),
            key.limit == Some(None),
        ),
        (None, Some((l, u))) => (
            l,
            l.saturating_sub(u)
                .min(account.plan_limit.unwrap_or(u64::MAX)),
            false,
        ),
        (None, None) => return Ok(None),
    };
    Ok(Some(BudgetSnapshot {
        remaining,
        limit: Some(limit),
        cycle_start_epoch_secs: None,
        cycle_end_epoch_secs: None,
        source: if complete {
            BudgetSource::UsageEndpoint
        } else {
            BudgetSource::Ceiling
        },
        observed_at_epoch_secs: now_secs,
    }))
}

#[derive(Deserialize)]
struct FirecrawlUsage {
    success: Option<bool>,
    data: Record<FirecrawlUsageData>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct FirecrawlUsageData {
    remaining_credits: Option<serde_json::Number>,
    plan_credits: Option<serde_json::Number>,
    billing_period_start: Option<String>,
    billing_period_end: Option<String>,
}

/// Remaining credits and billing period from Firecrawl `/v2/team/credit-usage`.
pub(crate) fn parse_firecrawl_usage(body: &str, now_secs: u64) -> Result<Option<BudgetSnapshot>> {
    let Record(usage): Record<FirecrawlUsage> =
        serde_json::from_str(body).context("firecrawl credit usage is not JSON")?;
    let Record(data) = usage.data;
    // Reading a fractional value through f64 can round a balance just below
    // one full credit up to the next integer. Use exact JSON integers only.
    let Some(remaining) = data.remaining_credits.and_then(|v| v.as_u64()) else {
        return Ok(None);
    };
    let limit = match data.plan_credits {
        Some(value) => match value.as_u64() {
            Some(n) if n >= remaining => Some(n),
            _ => return Ok(None),
        },
        None => None,
    };
    if usage.success != Some(true) {
        return Ok(None);
    }
    let (start, end) = match (data.billing_period_start, data.billing_period_end) {
        (None, None) => (None, None),
        (Some(start), Some(end)) => {
            let (Some(start), Some(end)) = (parse_rfc3339(&start), parse_rfc3339(&end)) else {
                return Ok(None);
            };
            // Prove the *entire* observation second is in the reported
            // cycle. For holds, include every second that could overlap it:
            // never drop a start-second attempt or expire a hold early.
            if start.ceil > now_secs || end.floor <= now_secs {
                return Ok(None);
            }
            (Some(start.floor), Some(end.ceil))
        }
        _ => return Ok(None),
    };
    Ok(Some(BudgetSnapshot {
        remaining,
        limit,
        cycle_start_epoch_secs: start,
        cycle_end_epoch_secs: end,
        source: BudgetSource::UsageEndpoint,
        observed_at_epoch_secs: now_secs,
    }))
}

/// Exact integer bounds of a provider timestamp. Only the presence of a
/// nonzero fractional digit matters, even beyond nanosecond precision.
#[derive(Debug, PartialEq)]
struct EpochBounds {
    floor: u64,
    ceil: u64,
}

fn parse_rfc3339(raw: &str) -> Option<EpochBounds> {
    let (date, rest) = raw.trim().split_once(['T', 't', ' '])?;
    if !crate::calendar::is_iso_date(date) {
        return None;
    }
    let mut dp = date.split('-');
    let (year, month, day): (i64, u32, u32) = (
        dp.next()?.parse().ok()?,
        dp.next()?.parse().ok()?,
        dp.next()?.parse().ok()?,
    );
    let (time, zone) = rest.split_at(rest.find(['Z', 'z', '+', '-'])?);
    let (clock, fractional) = match time.split_once('.') {
        Some((clock, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (clock, digits.bytes().any(|b| b != b'0'))
        }
        Some(_) => return None,
        None => (time, false),
    };
    let mut fields = clock.split(':');
    let mut next = || {
        let field = fields.next()?;
        (field.len() == 2 && field.bytes().all(|c| c.is_ascii_digit()))
            .then(|| field.parse::<i64>().ok())?
    };
    let (hour, minute, second) = (next()?, next()?, next()?);
    if !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
        || fields.next().is_some()
    {
        return None;
    }
    let offset = match zone {
        "Z" | "z" => 0,
        _ if zone.starts_with(['+', '-']) => {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let (h, m) = zone[1..].split_once(':')?;
            if h.len() != 2
                || m.len() != 2
                || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let (h, m) = (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?);
            if h > 23 || m > 59 {
                return None;
            }
            sign * (h * 3_600 + m * 60)
        }
        _ => return None,
    };
    let floor = u64::try_from(
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second - offset,
    )
    .ok()?;
    let ceil = floor.checked_add(u64::from(fractional))?;
    (ceil <= super::credits::YEAR_10000).then_some(EpochBounds { floor, ceil })
}

/// Usage endpoints queried by [`super::refresh_stale_budgets`].
#[derive(Debug, Clone)]
pub struct UsageEndpoints {
    pub tavily_url: String,
    pub firecrawl_url: String,
}

impl Default for UsageEndpoints {
    fn default() -> Self {
        Self {
            tavily_url: TAVILY_USAGE_ENDPOINT.to_string(),
            firecrawl_url: FIRECRAWL_USAGE_ENDPOINT.to_string(),
        }
    }
}

/// How soon an endpoint that gave no answer in time is asked again.
pub(crate) const UNANSWERED_RETRY_SECS: u64 = 300;

/// Adaptive wait before asking a usage endpoint again after a reported snapshot.
///
/// Healthy snapshots (`> 20%` remaining and on pace) wait 1 hour, low-headroom or over-pace
/// snapshots wait 15 minutes, and exhausted snapshots (`remaining == 0`) back off to 6 hours.
/// Waits are capped at the known `cycle_end_epoch_secs` (or the next UTC month boundary when an
/// undated provider is exhausted) so rollovers are detected on the first search after reset.
pub(crate) fn refresh_wait_secs(snapshot: Option<&BudgetSnapshot>, now_secs: u64) -> u64 {
    let Some(snapshot) = snapshot else {
        return REFRESH_TTL_SECS;
    };
    let mut wait = if snapshot.remaining == 0 {
        EXHAUSTED_REFRESH_TTL_SECS
    } else {
        let low_fraction = snapshot
            .limit
            .is_some_and(|limit| limit > 0 && snapshot.remaining.saturating_mul(5) <= limit);
        let pacing_over = matches!(
            (
                snapshot.limit,
                snapshot.cycle_start_epoch_secs,
                snapshot.cycle_end_epoch_secs,
            ),
            (Some(limit), Some(start), Some(end))
                if over_pace(snapshot.remaining, limit, start, end, now_secs)
        );
        if low_fraction || pacing_over {
            LOW_HEADROOM_REFRESH_TTL_SECS
        } else {
            REFRESH_TTL_SECS
        }
    };
    if let Some(end) = snapshot.cycle_end_epoch_secs {
        wait = wait.min(end.saturating_sub(now_secs));
    } else if snapshot.remaining == 0 {
        let (_, next_month) = utc_month_bounds(now_secs);
        wait = wait.min(next_month.saturating_sub(now_secs));
    }
    wait
}

pub(crate) fn needs_refresh(entry: Option<&ProviderHealthEntry>, key: &str, now_secs: u64) -> bool {
    entry
        .and_then(|entry| entry.budget_refresh_after.get(key))
        // A time further ahead than any wait was written before the clock was set back.
        .is_none_or(|&after| now_secs >= after || after > now_secs + EXHAUSTED_REFRESH_TTL_SECS)
}

/// Asks one provider's usage endpoint.
pub(crate) async fn fetch_usage(
    ctx: &RuntimeContext,
    provider: ConcreteProvider,
    secret: &str,
    endpoints: &UsageEndpoints,
) -> RefreshOutcome {
    let limit = ctx.config.timeout.min(REFRESH_TIMEOUT);
    let request = request_usage(ctx, provider, secret, endpoints, limit * 2);
    match tokio::time::timeout(limit, request).await {
        Ok(Ok(snapshot)) => RefreshOutcome::Reported(snapshot),
        Ok(Err(err)) => {
            crate::log::warn!(
                "search budget refresh for {} failed: {err:#}",
                provider.as_str()
            );
            if err.is::<NoResponse>() {
                RefreshOutcome::Unanswered
            } else {
                RefreshOutcome::Failed
            }
        }
        Err(_) => {
            crate::log::warn!(
                "search budget refresh for {} got no answer in {limit:?}",
                provider.as_str()
            );
            RefreshOutcome::Unanswered
        }
    }
}

/// The endpoint could not be reached, or closed the connection without a response.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct NoResponse(String);

async fn request_usage(
    ctx: &RuntimeContext,
    provider: ConcreteProvider,
    secret: &str,
    endpoints: &UsageEndpoints,
    timeout: Duration,
) -> Result<Option<BudgetSnapshot>> {
    let client = ctx.http_client()?;
    let url = match provider {
        ConcreteProvider::Tavily => &endpoints.tavily_url,
        ConcreteProvider::Firecrawl => &endpoints.firecrawl_url,
        _ => bail!("{} does not report usage", provider.as_str()),
    };
    let mut resp = client
        .get(url)
        .timeout(timeout)
        .header("Authorization", format!("Bearer {secret}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|err| {
            NoResponse(format!(
                "{} usage request failed: {}",
                provider.as_str(),
                err
            ))
        })?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        bail!(
            "{} usage endpoint returned HTTP {status}",
            provider.as_str()
        );
    }
    if !resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|ct| ct.to_ascii_lowercase().contains("json"))
    {
        bail!("{} usage endpoint did not return JSON", provider.as_str());
    }
    let body =
        crate::transport::encoding::read_http1_body_bounded(&mut resp, MAX_USAGE_RESPONSE_BYTES)
            .await
            .map_err(|_| anyhow::anyhow!("{} usage body read failed", provider.as_str()))?;
    let body = std::str::from_utf8(&body).context("invalid usage response encoding")?;
    match provider {
        ConcreteProvider::Tavily => parse_tavily_usage(body, now_epoch_secs()),
        _ => parse_firecrawl_usage(body, now_epoch_secs()),
    }
}

fn budgets_path(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join(BUDGETS_FILE_NAME)
}

pub(super) const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const BUDGET_VERSION: u8 = 2;

/// All authoritative state is replaced together while holding search-state.lock.
/// The accounting book is private and must never be serialized as an API response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    pub(super) version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) migrated_from: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub policy: Option<BudgetPolicy>,
    #[serde(deserialize_with = "unique_map")]
    pub providers: BTreeMap<String, UserBudget>,
    #[serde(deserialize_with = "object")]
    pub(super) book: super::credits::Book,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            version: BUDGET_VERSION,
            migrated_from: None,
            policy: None,
            providers: BTreeMap::new(),
            book: Default::default(),
        }
    }
}

pub(super) fn read_config_bytes(state_dir: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let path = budgets_path(state_dir);
    let Some(file) = crate::fs_private::open_private_read_optional(&path)
        .with_context(|| format!("failed to open {}", path.display()))?
    else {
        return Ok(None);
    };
    let mut raw = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("failed to read {}", path.display()))?;
    anyhow::ensure!(
        raw.len() as u64 <= MAX_CONFIG_BYTES,
        "search budget file exceeds its size limit"
    );
    Ok(Some(raw))
}

// JSON structs normally accept positional arrays. Financial records use
// named fields so removing one cannot shift another into its place.
#[derive(Deserialize)]
#[serde(transparent, bound(deserialize = "T: Deserialize<'de>"))]
pub(super) struct Record<T>(#[serde(deserialize_with = "object")] pub(super) T);

fn object<'de, D, T>(decoder: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
        type Value = T;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a named credit record")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            map: A,
        ) -> std::result::Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    decoder.deserialize_map(Object(std::marker::PhantomData))
}

// serde's default BTreeMap deserializer silently replaces duplicate keys.
// Reject duplicates before they can drop a grant or an unresolved attempt.
pub(super) fn unique_map<'de, D, K, V>(
    deserializer: D,
) -> std::result::Result<BTreeMap<K, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct Unique<K, V>(std::marker::PhantomData<(K, V)>);
    impl<'de, K: Deserialize<'de> + Ord, V: Deserialize<'de>> serde::de::Visitor<'de> for Unique<K, V> {
        type Value = BTreeMap<K, V>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique credit records")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut source: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut map = BTreeMap::new();
            while let Some((key, Record(value))) = source.next_entry::<K, Record<V>>()? {
                if map.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate credit record"));
                }
            }
            Ok(map)
        }
    }
    deserializer.deserialize_map(Unique(std::marker::PhantomData))
}

pub(super) fn decode_unique_map<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<BTreeMap<String, T>> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let entries = unique_map(&mut decoder)?;
    decoder.end()?;
    Ok(entries)
}

pub fn read_budget_config_strict(state_dir: &Path) -> Result<BudgetConfig> {
    let Some(raw) = read_config_bytes(state_dir)? else {
        super::migration::require_fresh(state_dir)?;
        return Ok(BudgetConfig::default());
    };
    let config = decode_current(&raw)?;
    super::migration::require_retired(state_dir)?;
    let sealed = super::migration::check_activation(state_dir, &config)?;
    anyhow::ensure!(
        sealed || config.migrated_from.is_none(),
        "unfinished credit migration. Drain writers and run pleb session migrate --writers-drained"
    );
    Ok(config)
}

pub(super) fn decode_current(raw: &[u8]) -> Result<BudgetConfig> {
    let Record(config): Record<BudgetConfig> = serde_json::from_slice(raw).context(
        "invalid search-credits.json. Preserve this ledger and recover the latest valid copy",
    )?;
    anyhow::ensure!(
        config.version == BUDGET_VERSION,
        "unsupported search budget version {}",
        config.version
    );
    config.validate()?;
    Ok(config)
}

pub fn read_user_budgets(state_dir: &Path) -> Result<BTreeMap<String, UserBudget>> {
    Ok(read_budget_config_strict(state_dir)?.providers)
}

pub fn saved_policy(state_dir: &Path) -> Result<BudgetPolicy> {
    Ok(read_budget_config_strict(state_dir)?
        .policy
        .unwrap_or_default())
}

pub(super) fn save_budget_config(state_dir: &Path, config: &BudgetConfig) -> Result<()> {
    super::migration::require_retired(state_dir)?;
    let active = super::migration::check_activation(state_dir, config)?;
    publish_ledger(state_dir, config)?;
    if !active {
        super::migration::record_activation(state_dir, config)?;
    }
    Ok(())
}

/// The sole ledger writer. Conversion calls it before retiring exact
/// pre-upgrade bytes, under exclusive writer admission.
pub(super) fn publish_ledger(state_dir: &Path, config: &BudgetConfig) -> Result<()> {
    config.validate()?;
    let json = serde_json::to_vec(config)?;
    anyhow::ensure!(
        json.len() as u64 <= MAX_CONFIG_BYTES,
        "search budget file exceeds its size limit"
    );
    let path = budgets_path(state_dir);
    write_private_file_atomic(&path, &json)?;
    cleanup_abandoned_atomic_temps(&path);
    Ok(())
}

/// Saves the default policy for searches that do not pass one.
pub fn set_saved_policy(state_dir: &Path, policy: BudgetPolicy) -> Result<()> {
    ensure_private_dir(state_dir)?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let mut config = read_budget_config_strict(state_dir)?;
    config.policy = Some(policy);
    save_budget_config(state_dir, &config)
}

/// Change requested by `pleb auth budget <provider>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetDeclaration {
    Allowance {
        credits: u64,
        period: AllowancePeriod,
    },
    Paid(bool),
    Clear,
}

/// Applies declarations to `search-credits.json` in one locked transaction and returns the
/// resulting entry.
pub fn declare_user_budgets(
    state_dir: &Path,
    provider: &str,
    declarations: &[BudgetDeclaration],
) -> Result<Option<UserBudget>> {
    ensure_private_dir(state_dir)?;
    let concrete = super::credits::metered_provider(provider)?;
    let replaces = |declaration: &BudgetDeclaration| {
        matches!(
            declaration,
            BudgetDeclaration::Clear | BudgetDeclaration::Allowance { .. }
        )
    };
    let idle = declarations
        .iter()
        .any(replaces)
        .then(|| super::credits::IdleProvider::acquire(state_dir, concrete))
        .transpose()?;
    let _lock = acquire_private_lock(&state_dir.join(LOCK_FILE_NAME))?;
    let mut config = read_budget_config_strict(state_dir)?;
    let now_secs = now_epoch_secs();
    if let Some(idle) = &idle {
        config.book.retire_grant(idle, now_secs)?;
    }
    for &declaration in declarations {
        match declaration {
            BudgetDeclaration::Clear => {
                config.providers.remove(provider);
            }
            BudgetDeclaration::Paid(paid) => {
                apply_default_budget(&mut config.providers, concrete);
                let entry = config.providers.entry(provider.to_string()).or_default();
                entry.paid = paid;
                entry.free = !paid;
            }
            BudgetDeclaration::Allowance { credits, period } => {
                let entry = config.providers.entry(provider.to_string()).or_default();
                (
                    entry.allowance,
                    entry.period,
                    entry.declared_at_epoch_secs,
                    entry.spent,
                ) = (Some(credits), Some(period), now_secs, 0);
                // A newly declared grant has no implicit billing designation.
                entry.free = false;
                entry.origin = GrantOrigin::Declared;
                entry.spent_period_key = entry.period_key(now_secs);
            }
        }
    }
    save_budget_config(state_dir, &config)?;
    Ok(config.providers.get(provider).cloned())
}

/// Applies one declaration to `search-credits.json` and returns the resulting entry.
pub fn declare_user_budget(
    state_dir: &Path,
    provider: &str,
    declaration: BudgetDeclaration,
) -> Result<Option<UserBudget>> {
    declare_user_budgets(state_dir, provider, &[declaration])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(extra: bool) -> SearchOptions {
        SearchOptions {
            extra_snippets: extra,
            ..SearchOptions::default()
        }
    }

    #[test]
    fn costs_follow_provider_pricing() {
        assert_eq!(
            estimated_cost(ConcreteProvider::Firecrawl, 5, &opts(false)),
            2
        );
        assert_eq!(
            estimated_cost(ConcreteProvider::Firecrawl, 20, &opts(false)),
            4
        );
        assert_eq!(estimated_cost(ConcreteProvider::Tavily, 5, &opts(true)), 2);
        assert_eq!(
            estimated_cost(ConcreteProvider::Serper, 20, &opts(false)),
            2
        );
        assert_eq!(
            estimated_cost(ConcreteProvider::Searxng, 20, &opts(false)),
            0
        );
    }

    #[test]
    fn brave_headers_take_the_monthly_value() {
        let s = parse_brave_rate_headers(Some("1, 2000"), Some("1, 1500"), Some("1, 86400"), 100)
            .unwrap();
        assert_eq!(s.remaining, 1500);
        assert_eq!(s.limit, Some(2000));
        assert_eq!(s.cycle_end_epoch_secs, Some(86_500));
        assert!(parse_brave_rate_headers(Some("1"), Some("1"), None, 0).is_none());
        // Live metered plans answer `1, 0` for both: uncapped, not exhausted.
        assert!(
            parse_brave_rate_headers(Some("1, 0"), Some("1, 0"), Some("1, 86400"), 0).is_none()
        );
    }

    #[test]
    fn no_invented_usage_or_unbounded_time_offsets() {
        for raw in [
            r#"{"account":{"plan_limit":1000}}"#,
            r#"{"account":{"plan_limit":1000},"key":{"limit":1}}"#,
        ] {
            assert_eq!(parse_tavily_usage(raw, 7).unwrap(), None);
        }
        for raw in [
            r#"{"data":{}}"#,
            r#"{"success":false,"data":{"remainingCredits":17}}"#,
            r#"{"data":{"remainingCredits":1,"billingPeriodEnd":"bad"}}"#,
        ] {
            assert_eq!(parse_firecrawl_usage(raw, 7).unwrap(), None);
        }
        for suffix in ["+24:00", "-03:60", "+9223372036854775807:00", "-8:1"] {
            assert!(parse_rfc3339(&format!("2026-12-01T00:00:00{suffix}")).is_none());
        }
    }

    #[test]
    fn contradictory_or_incomplete_provider_reports_do_not_prove_headroom() {
        for (raw, ceiling) in [
            (
                r#"{"account":{"plan_usage":1},"key":{"limit":50,"usage":0}}"#,
                50,
            ),
            (
                r#"{"account":{"plan_limit":50,"plan_usage":0},"key":{"usage":50}}"#,
                50,
            ),
            (
                r#"{"account":{"plan_limit":1000,"plan_usage":15},"key":{"limit":1}}"#,
                1,
            ),
            (
                r#"{"account":{"plan_limit":40},"key":{"limit":50,"usage":0}}"#,
                40,
            ),
            (r#"{"account":{"plan_limit":50,"plan_usage":5}}"#, 45),
            (
                r#"{"account":{"plan_limit":50,"plan_usage":5},"key":null}"#,
                45,
            ),
            (r#"{"key":{"limit":50,"usage":50}}"#, 0),
        ] {
            let report = parse_tavily_usage(raw, 1).unwrap().unwrap();
            assert_eq!(
                (report.source, report.remaining),
                (BudgetSource::Ceiling, ceiling)
            );
            let user = UserBudget {
                free: true,
                ..Default::default()
            };
            let (standing, status) = evaluate(
                ConcreteProvider::Tavily,
                Some(&entry(report)),
                Some(&user),
                None,
                2,
                1,
            );
            assert_eq!(standing == BudgetStanding::Exhausted, ceiling < 2);
            assert!(!status.as_ref().unwrap().balance_known);
            assert!(free_refusal(status.as_ref(), false).is_some());
        }
        let unlimited =
            r#"{"account":{"plan_usage":1,"plan_limit":5},"key":{"limit":null,"usage":50}}"#;
        let report = parse_tavily_usage(unlimited, 1).unwrap().unwrap();
        assert_eq!(
            (report.source, report.remaining),
            (BudgetSource::UsageEndpoint, 4)
        );
        for raw in [
            r#"{"data":{"remainingCredits":50}}"#,
            r#"{"success":true,"data":{"planCredits":2,"remainingCredits":3}}"#,
            r#"{"success":true,"data":{"remainingCredits":0.999999999999999999}}"#,
            r#"{"success":true,"data":{"remainingCredits":1,"billingPeriodEnd":"malformed"}}"#,
            r#"{"success":true,"data":{"remainingCredits":1,"billingPeriodStart":"1970-01-01T00:00:00Z","billingPeriodEnd":"1970-01-01T00:00:01Z"}}"#,
        ] {
            assert!(parse_firecrawl_usage(raw, 10).unwrap().is_none());
        }
        assert!(parse_tavily_usage(r#"{"account":[0,100]}"#, 10).is_err());
        assert!(parse_firecrawl_usage(r#"{"success":true,"data":[1,2]}"#, 10).is_err());
        for ts in [
            "2026-01-01T00:00:00",
            "2026-01-01T12:30:15.garbageZ",
            "2026-01-01T0:0:0Z",
        ] {
            assert!(parse_rfc3339(ts).is_none());
        }
        for (limit, remaining, reset) in [
            ("1,5", "0,6", "0,10"),
            ("1,5,10", "0,5", "0,10"),
            ("1,5", "0,1", "0,18446744073709551615"),
            ("1,5", "0,1", "0,0"),
        ] {
            assert!(
                parse_brave_rate_headers(Some(limit), Some(remaining), Some(reset), 10).is_none()
            );
        }
    }

    #[test]
    fn late_spend_cannot_roll_back_the_period() {
        let mut grant = default_budget(ConcreteProvider::Exa).unwrap();
        grant.record_spend(8, 40 * 86_400);
        let january = grant.clone();
        grant.record_spend(1, 0);
        assert_eq!(grant, january);
        assert_eq!(grant.remaining(0), Some(0));
    }

    #[test]
    fn tavily_usage_takes_the_tighter_of_plan_and_key() {
        let body =
            r#"{"key":{"usage":10,"limit":100},"account":{"plan_usage":950,"plan_limit":1000}}"#;
        let s = parse_tavily_usage(body, 7).unwrap().unwrap();
        assert_eq!((s.remaining, s.limit), (50, Some(1000)));
        let unlimited = r#"{"key":{"usage":10,"limit":null},"account":{}}"#;
        assert!(parse_tavily_usage(unlimited, 7).unwrap().is_none());
    }

    #[test]
    fn billing_boundaries_reject_bad_fractions_leap_seconds_and_incomplete_pairs() {
        let body = r#"{"success":true,"data":{"remainingCredits":2,"billingPeriodStart":"1970-01-01T00:00:00.000Z","billingPeriodEnd":"1970-01-02T00:00:00.000Z"}}"#;
        assert_eq!(
            parse_firecrawl_usage(body, 61)
                .unwrap()
                .unwrap()
                .cycle_end_epoch_secs,
            Some(86_400)
        );
        for suffix in [
            "00.Z",
            "00.0.Z",
            "00.01xZ",
            "00.5+25:00",
            "00Z01:00",
            "00z00:00",
            "60Z",
        ] {
            for date in ["1970-01-01", "1970-01-02"] {
                let invalid = body.replace(
                    &format!("{date}T00:00:00.000Z"),
                    &format!("{date}T00:00:{suffix}"),
                );
                assert!(
                    parse_firecrawl_usage(&invalid, 61).unwrap().is_none(),
                    "{invalid}"
                );
            }
        }
        for field in ["billingPeriodStart", "billingPeriodEnd"] {
            let mut partial: serde_json::Value = serde_json::from_str(body).unwrap();
            partial["data"].as_object_mut().unwrap().remove(field);
            assert!(parse_firecrawl_usage(&partial.to_string(), 61)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn firecrawl_only_accepts_observations_fully_inside_the_cycle() {
        let body = r#"{"success":true,"data":{"remainingCredits":2,"planCredits":3,"billingPeriodStart":"1970-01-01T05:30:10.523+05:30","billingPeriodEnd":"1970-01-01T00:00:20.523Z"}}"#;
        for now in [9, 10, 20, 21] {
            assert_eq!(parse_firecrawl_usage(body, now).unwrap(), None, "{now}");
        }
        for now in [11, 19] {
            let s = parse_firecrawl_usage(body, now).unwrap().unwrap();
            assert_eq!(s.cycle_start_epoch_secs, Some(10));
            assert_eq!(s.cycle_end_epoch_secs, Some(21));
            assert!(s.valid_for(ConcreteProvider::Firecrawl));
        }
        let exact = body.replace(".523", ".000");
        let s = parse_firecrawl_usage(&exact, 10).unwrap().unwrap();
        assert_eq!(
            (s.cycle_start_epoch_secs, s.cycle_end_epoch_secs),
            (Some(10), Some(20))
        );
        assert!(parse_firecrawl_usage(&exact, 20).unwrap().is_none());
        let too_late = body.replace("1970-01-01T00:00:20.523Z", "9999-12-31T23:59:59.1-01:00");
        assert!(parse_firecrawl_usage(&too_late, 15).unwrap().is_none());
    }

    #[test]
    fn fractional_timestamp_bounds_are_exact_across_offsets_and_date_rollovers() {
        for (timestamp, floor, ceil) in [
            ("1970-01-02T00:00:00Z", 86_400, 86_400),
            ("1970-01-02T01:00:00.000+01:00", 86_400, 86_400),
            ("1970-01-02T00:00:00.999Z", 86_400, 86_401),
            ("1970-01-02T00:00:00.0000001+00:00", 86_400, 86_401),
            ("1970-01-01T23:59:59.000000000000000001Z", 86_399, 86_400),
            (
                "2024-02-29T23:45:59.523-04:00",
                1_709_264_759,
                1_709_264_760,
            ),
        ] {
            assert_eq!(
                parse_rfc3339(timestamp),
                Some(EpochBounds { floor, ceil }),
                "{timestamp}"
            );
        }
        assert_eq!(parse_rfc3339("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59.999Z"), None);
    }

    #[test]
    fn firecrawl_usage_reads_billing_period() {
        let body = r#"{"success":true,"data":{"remainingCredits":812,"planCredits":1000,"billingPeriodStart":"2026-12-01T00:00:00Z","billingPeriodEnd":"2026-12-31T23:59:59.000Z"}}"#;
        let s = parse_firecrawl_usage(body, 1_798_675_200).unwrap().unwrap();
        assert_eq!(s.remaining, 812);
        assert_eq!(s.limit, Some(1000));
        assert_eq!(s.cycle_start_epoch_secs, Some(1_796_083_200));
    }

    fn entry(snapshot: BudgetSnapshot) -> ProviderHealthEntry {
        ProviderHealthEntry {
            budget: Some(snapshot),
            ..ProviderHealthEntry::default()
        }
    }

    fn snapshot(remaining: u64, limit: u64, start: u64, end: u64) -> BudgetSnapshot {
        BudgetSnapshot {
            remaining,
            limit: Some(limit),
            cycle_start_epoch_secs: Some(start),
            cycle_end_epoch_secs: Some(end),
            source: BudgetSource::UsageEndpoint,
            observed_at_epoch_secs: start,
        }
    }

    #[test]
    fn standing_tracks_pace_exhaustion_and_cycle_end() {
        let p = ConcreteProvider::Firecrawl;
        // Day 3 of 30 with 95% left: on pace.
        let e = entry(snapshot(950, 1000, 0, 30 * 86_400));
        assert_eq!(
            evaluate(p, Some(&e), None, None, 2, 3 * 86_400).0,
            BudgetStanding::OnPace
        );
        // Day 3 of 30 with 50% left: over pace.
        let e = entry(snapshot(500, 1000, 0, 30 * 86_400));
        assert_eq!(
            evaluate(p, Some(&e), None, None, 2, 3 * 86_400).0,
            BudgetStanding::Conserve
        );
        // Less than one search left.
        let e = entry(snapshot(1, 1000, 0, 30 * 86_400));
        assert_eq!(
            evaluate(p, Some(&e), None, None, 2, 3 * 86_400).0,
            BudgetStanding::Exhausted
        );
        // Cycle over: unknown until refreshed.
        assert_eq!(
            evaluate(p, Some(&e), None, None, 2, 31 * 86_400).0,
            BudgetStanding::Unknown
        );
        // Rotated key invalidates the snapshot.
        let mut rotated = e.clone();
        rotated.key_fingerprint = Some("old".into());
        assert_eq!(
            evaluate(p, Some(&rotated), None, Some("new"), 2, 3 * 86_400).0,
            BudgetStanding::Unknown
        );
        assert_eq!(
            evaluate(ConcreteProvider::Searxng, None, None, None, 0, 0).0,
            BudgetStanding::Unmetered
        );
    }

    #[test]
    fn user_budgets_spend_down_and_mark_paid() {
        let now = 40 * 86_400;
        let mut once = UserBudget {
            allowance: Some(3),
            period: Some(AllowancePeriod::Once),
            declared_at_epoch_secs: 1,
            ..UserBudget::default()
        };
        let p = ConcreteProvider::Serper;
        assert_eq!(
            evaluate(p, None, Some(&once), None, 1, now).0,
            BudgetStanding::Conserve
        );
        once.record_spend(3, now);
        assert_eq!(
            evaluate(p, None, Some(&once), None, 1, now).0,
            BudgetStanding::Exhausted
        );

        let mut monthly = UserBudget {
            allowance: Some(100),
            period: Some(AllowancePeriod::Monthly),
            ..UserBudget::default()
        };
        monthly.record_spend(100, now);
        assert_eq!(
            evaluate(p, None, Some(&monthly), None, 1, now).0,
            BudgetStanding::Exhausted
        );
        // A new UTC month restores the allowance.
        assert_eq!(
            evaluate(p, None, Some(&monthly), None, 1, now + 40 * 86_400).0,
            BudgetStanding::OnPace
        );
        let paid = UserBudget {
            paid: true,
            ..UserBudget::default()
        };
        assert_eq!(
            evaluate(p, None, Some(&paid), None, 1, now).0,
            BudgetStanding::Conserve
        );
    }

    #[test]
    fn undeclared_serper_is_conserved_and_exa_is_paced_against_its_free_month() {
        let now = 1_796_083_200; // 2026-12-01T00:00:00Z, start of a cycle
        let serper = default_budget(ConcreteProvider::Serper).unwrap();
        let (standing, status) =
            evaluate(ConcreteProvider::Serper, None, Some(&serper), None, 1, now);
        assert_eq!(standing, BudgetStanding::Conserve);
        assert_eq!(status.unwrap().source, Some(BudgetSource::Default));

        assert_eq!(
            exa_free_monthly_requests(),
            2_500,
            "lite: $10 at $4 per 1,000"
        );
        let mut exa = default_budget(ConcreteProvider::Exa).unwrap();
        let (standing, status) = evaluate(ConcreteProvider::Exa, None, Some(&exa), None, 1, now);
        // A guessed balance ranks with unseen ones rather than ahead of the intent order.
        assert_eq!(standing, BudgetStanding::Unknown);
        let status = status.unwrap();
        assert_eq!(status.remaining, Some(exa_free_monthly_requests()));
        assert_eq!(status.source, Some(BudgetSource::Default));

        // Spending most of the month's grant on day one falls behind pace; the next month resets.
        exa.record_spend(exa_free_monthly_requests() - 10, now);
        let (standing, _) = evaluate(ConcreteProvider::Exa, None, Some(&exa), None, 1, now);
        assert_eq!(standing, BudgetStanding::Conserve);
        let next_month = now + 31 * 86_400;
        let (standing, status) =
            evaluate(ConcreteProvider::Exa, None, Some(&exa), None, 1, next_month);
        assert_eq!(standing, BudgetStanding::Unknown);
        assert_eq!(status.unwrap().remaining, Some(exa_free_monthly_requests()));

        // A stored default (written when spend was first recorded) follows the current
        // allowance rather than the one in force when it was saved.
        let mut stale = BTreeMap::new();
        let mut old = default_budget(ConcreteProvider::Exa).unwrap();
        old.allowance = Some(1_428);
        old.record_spend(480, now);
        stale.insert("exa".to_string(), old);
        apply_default_budget(&mut stale, ConcreteProvider::Exa);
        assert_eq!(stale["exa"].allowance, Some(exa_free_monthly_requests()));
        assert_eq!(stale["exa"].spent, 480);

        // A user declaration replaces the default.
        let dir = std::path::PathBuf::from(format!("/tmp/pleb-t-{}-bd", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        declare_user_budget(
            &dir,
            "exa",
            BudgetDeclaration::Allowance {
                credits: 5_000,
                period: AllowancePeriod::Monthly,
            },
        )
        .unwrap();
        let config = read_budget_config_strict(&dir).unwrap();
        let budgets = &config.providers;
        assert_eq!(budgets["exa"].allowance, Some(5_000));
        assert_eq!(budgets["exa"].origin, GrantOrigin::Declared);
        let status = config
            .view(ConcreteProvider::Serper, Some("k"), 1, now)
            .1
            .unwrap();
        assert_eq!(status.source, Some(BudgetSource::Default));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_cost_and_default_monthly_credit_pacing() {
        let now = 1_796_083_200; // 2026-12-01T00:00:00Z
        assert_eq!(PARALLEL_FREE_MONTHLY_CREDITS, 5_000);
        for mode in ["turbo", "fast"] {
            assert_eq!(parallel_estimated_cost(1, mode), 1, "{mode}");
            assert_eq!(parallel_estimated_cost(10, mode), 1, "{mode}");
            assert_eq!(parallel_estimated_cost(15, mode), 6, "{mode}");
            assert_eq!(parallel_estimated_cost(20, mode), 11, "{mode}");
        }
        for mode in ["basic", "advanced"] {
            assert_eq!(parallel_estimated_cost(1, mode), 5, "{mode}");
            assert_eq!(parallel_estimated_cost(10, mode), 5, "{mode}");
            assert_eq!(parallel_estimated_cost(15, mode), 10, "{mode}");
            assert_eq!(parallel_estimated_cost(20, mode), 15, "{mode}");
        }

        let mut parallel = default_budget(ConcreteProvider::Parallel).unwrap();
        let (standing, status) = evaluate(
            ConcreteProvider::Parallel,
            None,
            Some(&parallel),
            None,
            1,
            now,
        );
        assert_eq!(standing, BudgetStanding::Unknown);
        let status = status.unwrap();
        assert_eq!(status.remaining, Some(5_000));
        assert_eq!(status.limit, Some(5_000));
        assert_eq!(status.source, Some(BudgetSource::Default));
        assert!(!status.balance_known);

        // Ahead of pace on day one moves to conserve; hitting 5,000 exhausts; next month resets.
        parallel.record_spend(4_995, now);
        assert_eq!(
            evaluate(
                ConcreteProvider::Parallel,
                None,
                Some(&parallel),
                None,
                1,
                now
            )
            .0,
            BudgetStanding::Conserve
        );
        // A 6-credit request (limit=15) cannot fit inside 5 remaining credits.
        assert_eq!(
            evaluate(
                ConcreteProvider::Parallel,
                None,
                Some(&parallel),
                None,
                6,
                now
            )
            .0,
            BudgetStanding::Exhausted
        );
        let next_month = now + 31 * 86_400;
        let (standing, status) = evaluate(
            ConcreteProvider::Parallel,
            None,
            Some(&parallel),
            None,
            1,
            next_month,
        );
        assert_eq!(standing, BudgetStanding::Unknown);
        assert_eq!(status.unwrap().remaining, Some(5_000));
    }

    #[test]
    fn a_snapshot_without_a_cycle_is_not_paced_against_the_calendar_month() {
        // Late in a UTC month with 5% left: calendar pacing would call this on pace or
        // conserve depending on the day, though Tavily's cycle runs from the signup date.
        let now = 1_798_675_200; // 2026-12-31T00:00:00Z
        let entry = ProviderHealthEntry {
            budget: Some(BudgetSnapshot {
                remaining: 50,
                limit: Some(1_000),
                cycle_start_epoch_secs: None,
                cycle_end_epoch_secs: None,
                source: BudgetSource::UsageEndpoint,
                observed_at_epoch_secs: now,
            }),
            ..ProviderHealthEntry::default()
        };
        let (standing, status) =
            evaluate(ConcreteProvider::Tavily, Some(&entry), None, None, 1, now);
        assert_eq!(standing, BudgetStanding::OnPace);
        assert_eq!(status.unwrap().cycle_end_epoch_secs, None);
    }

    #[test]
    fn ranking_respects_policy_and_keeps_duckduckgo_last() {
        use BudgetStanding::*;
        use ConcreteProvider::*;
        let order = [Exa, Tavily, Firecrawl, Brave, Serper, Searxng, DuckDuckGo];
        let standings: BTreeMap<_, _> = [
            (Exa, (Conserve, false)),
            (Tavily, (Exhausted, false)),
            (Firecrawl, (OnPace, false)),
            (Brave, (Unknown, false)),
            (Serper, (Conserve, true)),
            (Searxng, (Unmetered, false)),
        ]
        .into_iter()
        .collect();
        let none = BTreeMap::new();
        let plan = rank(&order, &standings, BudgetPolicy::Balanced, 0, &none);
        // Known headroom (Firecrawl, SearXNG) before unknown credits (Brave) before conserve.
        assert_eq!(
            plan.ranked,
            vec![Firecrawl, Searxng, Brave, Exa, Serper, DuckDuckGo]
        );
        assert_eq!(plan.conserve, vec![Exa, Serper]);
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].provider, Tavily);

        let plan = rank(&order, &standings, BudgetPolicy::FreeOnly, 0, &none);
        assert_eq!(plan.ranked, vec![Searxng, DuckDuckGo]);
        assert!(plan.conserve.is_empty());
        let skipped: Vec<_> = plan.skipped.into_iter().map(|s| s.provider).collect();
        assert_eq!(skipped, vec![Exa, Tavily, Firecrawl, Brave, Serper]);

        let plan = rank(&order, &standings, BudgetPolicy::Ignore, 0, &none);
        assert_eq!(plan.ranked, order.to_vec());
        assert!(plan.conserve.is_empty());
        assert!(plan.skipped.is_empty());
    }

    #[test]
    fn surcharge_note_only_fires_above_ten_for_tiered_providers() {
        let opts = SearchOptions::default();
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 10, 1, &opts, "fast"),
            None
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 15, 0, &opts, "fast"),
            None
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 14, 5, &opts, "fast").as_deref(),
            Some("limit=14 estimated at 5 Parallel credits (limit<=10 estimated at 1)")
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 15, 6, &opts, "fast").as_deref(),
            Some("limit=15 estimated at 6 Parallel credits (limit<=10 estimated at 1)")
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 14, 5, &opts, "basic"),
            None
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 15, 10, &opts, "basic").as_deref(),
            Some("limit=15 estimated at 10 Parallel credits (limit<=10 estimated at 5)")
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Parallel, 15, 10, &opts, "advanced")
                .as_deref(),
            Some("limit=15 estimated at 10 Parallel credits (limit<=10 estimated at 5)")
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Serper, 15, 2, &opts, "fast").as_deref(),
            Some("limit=15 estimated at 2 Serper credits (limit<=10 estimated at 1)")
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Firecrawl, 15, 4, &opts, "fast").as_deref(),
            Some("limit=15 estimated at 4 Firecrawl credits (limit<=10 estimated at 2)")
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Brave, 15, 1, &opts, "fast"),
            None
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::Exa, 20, 1, &opts, "fast"),
            None
        );
        assert_eq!(
            surcharge_note_for_mode(ConcreteProvider::DuckDuckGo, 20, 0, &opts, "fast"),
            None
        );
    }

    #[test]
    fn adaptive_refresh_wait_scales_with_headroom_and_caps_at_rollover() {
        let mid_month = days_from_civil(2027, 1, 15) as u64 * 86_400;
        let snap = |remaining: u64,
                    limit: Option<u64>,
                    start: Option<u64>,
                    end: Option<u64>,
                    observed: u64| BudgetSnapshot {
            remaining,
            limit,
            cycle_start_epoch_secs: start,
            cycle_end_epoch_secs: end,
            source: BudgetSource::UsageEndpoint,
            observed_at_epoch_secs: observed,
        };

        assert_eq!(refresh_wait_secs(None, mid_month), REFRESH_TTL_SECS);
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(201, Some(1_000), None, None, mid_month)),
                mid_month
            ),
            REFRESH_TTL_SECS
        );
        // <= 20% headroom tightens cadence to 15 minutes.
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(200, Some(1_000), None, None, mid_month)),
                mid_month
            ),
            LOW_HEADROOM_REFRESH_TTL_SECS
        );
        // Dated snapshot that is over pace (> 20% left, but burning ahead of cycle) tightens to 15m.
        let cycle_len = 30 * 86_400;
        let cycle_start = mid_month - 3 * 86_400;
        let cycle_end = cycle_start + cycle_len;
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(
                    500,
                    Some(1_000),
                    Some(cycle_start),
                    Some(cycle_end),
                    mid_month
                )),
                mid_month
            ),
            LOW_HEADROOM_REFRESH_TTL_SECS
        );
        // Exhausted backs off to 6 hours mid-month.
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(0, Some(1_000), None, None, mid_month)),
                mid_month
            ),
            EXHAUSTED_REFRESH_TTL_SECS
        );
        // Dated cycle_end caps both healthy and exhausted waits.
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(
                    0,
                    Some(1_000),
                    Some(mid_month - 10_000),
                    Some(mid_month + 120),
                    mid_month
                )),
                mid_month
            ),
            120
        );
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(
                    800,
                    Some(1_000),
                    Some(mid_month - 10_000),
                    Some(mid_month + 600),
                    mid_month
                )),
                mid_month
            ),
            600
        );
        // Undated exhausted snapshot near UTC month end caps at 00:00 UTC on the 1st.
        let jan1 = days_from_civil(2027, 1, 1) as u64 * 86_400;
        let dec31_late = jan1 - 300;
        assert_eq!(
            refresh_wait_secs(
                Some(&snap(0, Some(1_500), None, None, dec31_late)),
                dec31_late
            ),
            300
        );
    }

    #[test]
    fn needs_refresh_respects_exhausted_backoff_and_clock_setback() {
        let jan1 = days_from_civil(2027, 1, 1) as u64 * 86_400;
        let dec31_late = jan1 - 300;
        let key = "feedface00000099";

        // Exhausted undated snapshot near UTC month end schedules budget_refresh_after at jan1.
        let snap = BudgetSnapshot {
            remaining: 0,
            limit: Some(1_500),
            cycle_start_epoch_secs: None,
            cycle_end_epoch_secs: None,
            source: BudgetSource::UsageEndpoint,
            observed_at_epoch_secs: dec31_late,
        };
        let wait = refresh_wait_secs(Some(&snap), dec31_late);
        assert_eq!(dec31_late + wait, jan1);

        let mut entry = ProviderHealthEntry {
            key_fingerprint: Some(key.to_string()),
            budget: Some(snap),
            ..Default::default()
        };
        entry.budget_refresh_after.insert(key.to_string(), jan1);
        assert!(!needs_refresh(Some(&entry), key, jan1 - 1));
        assert!(needs_refresh(Some(&entry), key, jan1));

        // If the rollover probe fails and sets a 1h backoff, needs_refresh honors it (no spin),
        // and a 6h exhausted backoff is not treated as a clock setback.
        entry
            .budget_refresh_after
            .insert(key.to_string(), jan1 + REFRESH_TTL_SECS);
        assert!(!needs_refresh(Some(&entry), key, jan1 + 10));
        entry
            .budget_refresh_after
            .insert(key.to_string(), jan1 + EXHAUSTED_REFRESH_TTL_SECS);
        assert!(!needs_refresh(Some(&entry), key, jan1));
        assert!(needs_refresh(Some(&entry), key, jan1 - 1));
    }
}
