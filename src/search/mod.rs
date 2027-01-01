pub mod budget;
pub mod cache;
mod credits;
mod migration;
pub(crate) use migration::before_health_write;
pub use migration::{migrate as migrate_session, MigrationOutput};
pub mod onboarding;
pub mod providers;
pub mod read;
pub mod state;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

use crate::auth::{self, CredentialProvider, CredentialSource, ResolvedCredential};
use crate::calendar::now_unix_secs;
use crate::extract::url::normalize_crawl_url;
use crate::fs_private::{is_zero_u64, is_zero_usize};
use crate::runtime::RuntimeContext;
use crate::surface::SearchLimit;
use crate::usage::{
    record_stats_async, ExaVariant, FailureOp, PendingFailure, ProviderCallOutcome, SearchModeKind,
    StatsEvent,
};

pub use crate::policy::result_matches_site;
pub use onboarding::{
    decline_search_keys, search_onboarding, zero_key_search_hint, MissingSearchProvider,
    SearchCapabilityCoverage, SearchOnboarding, SearchOnboardingState, ZERO_KEY_SEARCH_HINT,
};
pub use providers::{clean_ddg_url, parse_brave_json, parse_ddg_html, parse_tavily_json};
pub use read::{
    execute_search_read_requests, prepare_search_read_requests, PreparedSearchReadRequests,
    SearchReadPlan,
};
pub use state::{
    civil_from_days, clear_provider_cooldown, clear_search_state, days_from_civil,
    parse_retry_after, provider_health_summary, ProviderHealthEntry,
};

pub use budget::{
    declare_user_budget, declare_user_budgets, read_budget_config_strict, read_user_budgets,
    saved_policy, set_saved_policy, AllowancePeriod, BudgetConfig, BudgetDeclaration, BudgetPolicy,
    BudgetSource, BudgetStanding, BudgetStatus, GrantOrigin, UsageEndpoints, UserBudget,
};

use budget::BudgetPlan;
pub use credits::{correct_credit, pending_credits, PendingCredit};
use providers::{
    execute_json_provider, search_ddg, JsonProviderRequest, ProviderFailure, ProviderSuccess,
    SearchHttpTransport,
};
use state::{
    is_cooldown_active, key_fingerprint, now_epoch_ms, now_epoch_secs,
    record_outcome_with_seq_sync, reserve_dispatch_with_seq_sync, reserve_explicit_sync,
    reserve_federated_sync, DispatchDecision, DispatchOutcome, OutcomeTarget, ProviderReservation,
    RefreshOutcome, RefreshRequest, SkippedProvider,
};

const BRAVE_SEARCH_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const TAVILY_SEARCH_ENDPOINT: &str = "https://api.tavily.com/search";
const SERPER_SEARCH_ENDPOINT: &str = "https://google.serper.dev/search";
const EXA_SEARCH_ENDPOINT: &str = "https://api.exa.ai/search";
const FIRECRAWL_SEARCH_ENDPOINT: &str = "https://api.firecrawl.dev/v2/search";
const PARALLEL_SEARCH_ENDPOINT: &str = "https://api.parallel.ai/v1/search";
const DDG_SEARCH_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
const MAX_EXTRA_SNIPPETS: usize = 5;
const MAX_ALTERNATE_URLS: usize = 3;
/// Reciprocal-rank-fusion constant. Lists here hold at most 20 results, so the usual k=60
/// flattened ranks until agreement alone decided order (two providers' 20th result beat one
/// provider's 1st); k=10 keeps a top hit above a pair of tail hits (1/11 > 2/30).
const RRF_K: f64 = 10.0;

/// Fewest results requested from a provider, so demotion, filters and deduplication have spare
/// candidates to promote. Every metered provider charges the same for 1 and 10 results.
const MIN_PROVIDER_RESULTS: usize = 10;

/// Social hosts whose posts rank behind every other result, with the query words that name each
/// platform and so keep its provider rank.
const SOCIAL_HOSTS: &[(&str, &[&str])] = &[
    ("facebook.com", &["facebook", "facebook.com"]),
    ("instagram.com", &["instagram", "instagram.com"]),
    ("pinterest.com", &["pinterest", "pinterest.com"]),
    ("reddit.com", &["reddit", "reddit.com", "subreddit"]),
    // "threads" alone usually means concurrency.
    ("threads.com", &["threads.com", "threads.net"]),
    ("threads.net", &["threads.com", "threads.net"]),
    ("tiktok.com", &["tiktok", "tiktok.com"]),
    (
        "twitter.com",
        &["twitter", "twitter.com", "x.com", "tweet", "tweets"],
    ),
    (
        "x.com",
        &["twitter", "twitter.com", "x.com", "tweet", "tweets"],
    ),
];
/// Upper bound on one provider request. Most search APIs answer in about a second; the
/// fetch-sized `--timeout` (30 s by default) still caps the whole `auto` chain.
const SEARCH_HOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Firecrawl `/v2/search` routinely takes 8–14 s on `site:` queries; give it a slightly wider
/// hop ceiling while still leaving room for fallback within the default 30 s chain timeout.
const FIRECRAWL_SEARCH_HOP_TIMEOUT: Duration = Duration::from_secs(15);

fn provider_hop_timeout(provider: ConcreteProvider) -> Duration {
    match provider {
        ConcreteProvider::Firecrawl => FIRECRAWL_SEARCH_HOP_TIMEOUT,
        _ => SEARCH_HOP_TIMEOUT,
    }
}
/// How long `federated` waits for the other providers once the first one has answered.
const FEDERATED_GRACE: Duration = Duration::from_millis(1_500);
/// How long a search waits for an unfinished usage refresh after its own answer is ready.
const REFRESH_GRACE: Duration = Duration::from_millis(750);

/// Search provider routing.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SearchProvider {
    #[default]
    Auto,
    Brave,
    Tavily,
    Serper,
    Exa,
    Firecrawl,
    Parallel,
    Searxng,
    #[value(name = "duckduckgo")]
    #[serde(rename = "duckduckgo")]
    DuckDuckGo,
    Federated,
}

impl SearchProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Serper => "serper",
            Self::Exa => "exa",
            Self::Firecrawl => "firecrawl",
            Self::Parallel => "parallel",
            Self::Searxng => "searxng",
            Self::DuckDuckGo => "duckduckgo",
            Self::Federated => "federated",
        }
    }

    pub const fn concrete(self) -> Option<ConcreteProvider> {
        match self {
            Self::Brave => Some(ConcreteProvider::Brave),
            Self::Tavily => Some(ConcreteProvider::Tavily),
            Self::Serper => Some(ConcreteProvider::Serper),
            Self::Exa => Some(ConcreteProvider::Exa),
            Self::Firecrawl => Some(ConcreteProvider::Firecrawl),
            Self::Parallel => Some(ConcreteProvider::Parallel),
            Self::Searxng => Some(ConcreteProvider::Searxng),
            Self::DuckDuckGo => Some(ConcreteProvider::DuckDuckGo),
            Self::Auto | Self::Federated => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, clap::ValueEnum)]
pub enum ConcreteProvider {
    Brave,
    Tavily,
    Serper,
    Exa,
    Firecrawl,
    Parallel,
    Searxng,
    #[value(name = "duckduckgo")]
    DuckDuckGo,
}

impl ConcreteProvider {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Brave,
        Self::Tavily,
        Self::Serper,
        Self::Exa,
        Self::Firecrawl,
        Self::Parallel,
        Self::Searxng,
        Self::DuckDuckGo,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Serper => "serper",
            Self::Exa => "exa",
            Self::Firecrawl => "firecrawl",
            Self::Parallel => "parallel",
            Self::Searxng => "searxng",
            Self::DuckDuckGo => "duckduckgo",
        }
    }

    pub(crate) const fn credential_provider(self) -> Option<CredentialProvider> {
        match self {
            Self::Brave => Some(CredentialProvider::Brave),
            Self::Tavily => Some(CredentialProvider::Tavily),
            Self::Serper => Some(CredentialProvider::Serper),
            Self::Exa => Some(CredentialProvider::Exa),
            Self::Firecrawl => Some(CredentialProvider::Firecrawl),
            Self::Parallel => Some(CredentialProvider::Parallel),
            Self::Searxng => Some(CredentialProvider::Searxng),
            Self::DuckDuckGo => None,
        }
    }

    pub(crate) const fn from_credential(cp: CredentialProvider) -> Option<Self> {
        match cp {
            CredentialProvider::Brave => Some(Self::Brave),
            CredentialProvider::Tavily => Some(Self::Tavily),
            CredentialProvider::Serper => Some(Self::Serper),
            CredentialProvider::Exa => Some(Self::Exa),
            CredentialProvider::Firecrawl => Some(Self::Firecrawl),
            CredentialProvider::Parallel => Some(Self::Parallel),
            CredentialProvider::Searxng => Some(Self::Searxng),
            _ => None,
        }
    }
}

/// Search routing intent.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Auto,
    Exact,
    Semantic,
}

impl SearchMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Exact => "exact",
            Self::Semantic => "semantic",
        }
    }
}

/// Search result recency filter.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Day,
    Week,
    Month,
    Year,
}

impl Freshness {
    pub fn brave_param(self) -> &'static str {
        match self {
            Self::Day => "pd",
            Self::Week => "pw",
            Self::Month => "pm",
            Self::Year => "py",
        }
    }

    pub fn ddg_param(self) -> &'static str {
        match self {
            Self::Day => "d",
            Self::Week => "w",
            Self::Month => "m",
            Self::Year => "y",
        }
    }

    pub(crate) fn time_range_param(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    pub(crate) fn serper_tbs(self) -> &'static str {
        match self {
            Self::Day => "qdr:d",
            Self::Week => "qdr:w",
            Self::Month => "qdr:m",
            Self::Year => "qdr:y",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub limit: SearchLimit,
    pub provider: SearchProvider,
    pub mode: SearchMode,
    pub freshness: Option<Freshness>,
    pub site: Option<String>,
    pub exclude_site: Option<String>,
    pub after: Option<String>,
    pub extra_snippets: bool,
    /// Retain distinct destinations for a focused read despite similar snippets.
    pub read_results: bool,
    /// Credit budget policy; `None` uses the policy saved with `pleb auth budget --policy`.
    pub budget: Option<BudgetPolicy>,
    /// Bypass the local short-TTL search result cache.
    pub no_cache: bool,
    /// Skip cached site-native docs-index augmentation on `--site` searches (CLI-only flag).
    pub no_site_index: bool,
}

/// Annotation attached to search hits whose URL path targets a raster/vector image asset.
pub const IMAGE_HIT_NOTE: &str = "Image URL; not readable as prose by pleb_fetch.";

/// Returns `true` when `raw_url`'s path ends in a raster/vector image extension
/// (`.png`, `.jpg`, `.jpeg`, `.webp`, `.gif`, `.svg`), ignoring query/fragment components.
pub fn is_image_url(raw_url: &str) -> bool {
    let path = url::Url::parse(raw_url)
        .ok()
        .map(|u| u.path().to_owned())
        .unwrap_or_else(|| {
            raw_url
                .split(['?', '#'])
                .next()
                .unwrap_or(raw_url)
                .to_owned()
        });
    let last = path.rsplit('/').next().unwrap_or(&path);
    let lower = last.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".svg"]
        .iter()
        .any(|ext| lower.ends_with(ext) && lower.len() > ext.len())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_snippets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternate_urls: Vec<String>,
    /// True when `url` targets an image asset rather than a prose document.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_image: bool,
    /// Optional hit-level guidance note (e.g., unreadable image asset warning).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl SearchResult {
    fn annotate_image_url(&mut self) {
        if is_image_url(&self.url) {
            self.is_image = true;
            if self.note.is_none() {
                self.note = Some(IMAGE_HIT_NOTE.to_string());
            }
        }
    }
}

/// Structured reason a provider was skipped or failed before falling back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    Exhausted,
    RateLimited,
    Cooldown,
    Empty,
    TimedOut,
    Error,
}

impl FallbackReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
            Self::RateLimited => "rate_limited",
            Self::Cooldown => "cooldown",
            Self::Empty => "empty",
            Self::TimedOut => "timed_out",
            Self::Error => "error",
        }
    }
}

/// One provider skipped, dropped, or failed before the winning search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FallbackEntry {
    pub provider: String,
    pub reason: FallbackReason,
}

impl FallbackEntry {
    pub fn new(provider: impl Into<String>, reason: FallbackReason) -> Self {
        Self {
            provider: provider.into(),
            reason,
        }
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct SearchResponse {
    pub provider: &'static str,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers_used: Vec<&'static str>,
    pub results: Vec<SearchResult>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub paced_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub collapsed_duplicates: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub site_dropped_results: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_from: Vec<FallbackEntry>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    /// Estimated provider credits consumed by this search (`0` on cached responses).
    /// Always populated by `pleb` while optional in the JSON Schema for v2 backward compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_credits: Option<u64>,
    /// Present when an uncached search crossed a multi-credit result-count tier (e.g. `limit > 10`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surcharge_warning: Option<String>,
    /// Optional session-scoped advisory warning (e.g. repeated uncached MCP searches; never cached).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Site-native docs-index format that served or fused into this `--site` search (e.g., `"sphinx"`, `"mkdocs"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_source: Option<String>,
    /// Minted history receipt ID (populated when opt-in history recorded this search; never serialized).
    #[serde(skip)]
    pub history_id: Option<String>,
}

impl SearchResponse {
    fn from_dispatch(
        provider: &'static str,
        providers_used: Vec<&'static str>,
        results: Vec<SearchResult>,
        paced_ms: u64,
        site_dropped_results: usize,
        fallback_from: Vec<FallbackEntry>,
    ) -> Self {
        Self {
            provider,
            providers_used,
            results,
            timing_ms: 0,
            paced_ms,
            collapsed_duplicates: 0,
            site_dropped_results,
            fallback_from,
            cached: false,
            estimated_credits: Some(0),
            surcharge_warning: None,
            warning: None,
            site_source: None,
            history_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchProviderStatus {
    pub configured: bool,
    pub source: Option<CredentialSource>,
    pub cooldown_remaining_secs: u64,
    pub month_requests: u32,
    pub last_error_status: Option<u16>,
    /// Remaining credits and routing standing (docs/34); omitted when nothing is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetStatus>,
}

#[derive(Debug, Clone)]
pub struct ProviderEndpoints {
    pub brave_url: String,
    pub tavily_url: String,
    pub serper_url: String,
    pub exa_url: String,
    pub firecrawl_url: String,
    pub parallel_url: String,
    pub ddg_url: String,
    /// Usage endpoints refreshed alongside `auto`/`federated` searches; `None` (the default)
    /// keeps budget snapshots to what search responses and local spend report.
    pub usage: Option<UsageEndpoints>,
}

impl Default for ProviderEndpoints {
    fn default() -> Self {
        Self {
            brave_url: BRAVE_SEARCH_ENDPOINT.to_string(),
            tavily_url: TAVILY_SEARCH_ENDPOINT.to_string(),
            serper_url: SERPER_SEARCH_ENDPOINT.to_string(),
            exa_url: EXA_SEARCH_ENDPOINT.to_string(),
            firecrawl_url: FIRECRAWL_SEARCH_ENDPOINT.to_string(),
            parallel_url: PARALLEL_SEARCH_ENDPOINT.to_string(),
            ddg_url: DDG_SEARCH_ENDPOINT.to_string(),
            usage: None,
        }
    }
}

impl ProviderEndpoints {
    /// Production search endpoints plus production usage endpoints.
    pub fn live() -> Self {
        Self {
            usage: Some(UsageEndpoints::default()),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone)]
enum ProviderAttempt {
    Skipped {
        provider: ConcreteProvider,
        cooldown_remaining_secs: u64,
        last_error_status: Option<u16>,
    },
    BudgetSkipped {
        provider: ConcreteProvider,
        reason: String,
    },
    Failed {
        provider: ConcreteProvider,
        status: Option<u16>,
        message: String,
        timed_out: bool,
    },
    /// Answered successfully with no results; `auto` moves on to the next candidate.
    Empty { provider: ConcreteProvider },
}

impl ProviderAttempt {
    fn provider(&self) -> ConcreteProvider {
        match self {
            Self::Skipped { provider, .. }
            | Self::BudgetSkipped { provider, .. }
            | Self::Failed { provider, .. }
            | Self::Empty { provider } => *provider,
        }
    }

    fn fallback_reason(&self) -> FallbackReason {
        match self {
            Self::BudgetSkipped { .. } => FallbackReason::Exhausted,
            Self::Skipped { .. } => FallbackReason::Cooldown,
            Self::Empty { .. } => FallbackReason::Empty,
            Self::Failed {
                provider,
                status,
                timed_out,
                ..
            } => {
                if *timed_out {
                    FallbackReason::TimedOut
                } else if matches!(status, Some(429))
                    || (*provider == ConcreteProvider::DuckDuckGo && *status == Some(202))
                {
                    FallbackReason::RateLimited
                } else if matches!(status, Some(402 | 432 | 433)) {
                    FallbackReason::Exhausted
                } else {
                    FallbackReason::Error
                }
            }
        }
    }
}

impl ProviderAttempt {
    fn format_summary(&self) -> String {
        let name = self.provider().as_str();
        match self {
            Self::Skipped {
                cooldown_remaining_secs,
                last_error_status,
                ..
            } => {
                let last =
                    last_error_status.map_or_else(String::new, |c| format!(", last HTTP {c}"));
                format!("{name}: skipped (cooldown {cooldown_remaining_secs}s remaining{last})")
            }
            Self::BudgetSkipped { reason, .. } => format!("{name}: skipped ({reason})"),
            Self::Failed {
                status: Some(code),
                message,
                ..
            } => format!("{name}: failed (HTTP {code}: {message})"),
            Self::Failed {
                status: None,
                message,
                ..
            } => format!("{name}: failed ({message})"),
            Self::Empty { .. } => format!("{name}: returned no results"),
        }
    }
}

pub fn search_provider_statuses(
    state_dir: &Path,
) -> Result<BTreeMap<String, SearchProviderStatus>> {
    let resolved = auth::resolve_credentials(state_dir, CredentialProvider::SEARCH_PROVIDERS)?;
    search_provider_statuses_from_resolved(state_dir, &resolved)
}

pub fn search_provider_statuses_from_resolved(
    state_dir: &Path,
    resolved: &BTreeMap<CredentialProvider, ResolvedCredential>,
) -> Result<BTreeMap<String, SearchProviderStatus>> {
    let by_provider = CredentialProvider::SEARCH_PROVIDERS
        .iter()
        .map(|&p| (p, resolved.get(&p)))
        .collect();
    build_search_provider_status_map(state_dir, &by_provider)
}

pub fn search_provider_statuses_from_results(
    state_dir: &Path,
    results: &[(CredentialProvider, Result<Option<ResolvedCredential>>)],
) -> Result<BTreeMap<String, SearchProviderStatus>> {
    let mut by_provider = HashMap::new();
    for (provider, res) in results {
        if provider.is_search_provider() {
            by_provider.insert(
                *provider,
                res.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?.as_ref(),
            );
        }
    }
    build_search_provider_status_map(state_dir, &by_provider)
}

fn build_search_provider_status_map(
    state_dir: &Path,
    by_provider: &HashMap<CredentialProvider, Option<&ResolvedCredential>>,
) -> Result<BTreeMap<String, SearchProviderStatus>> {
    let state::HealthSnapshot { health, config, .. } = state::read_health_snapshot(state_dir)?;
    let (now_secs, default_opts) = (now_unix_secs(), SearchOptions::default());
    let mut statuses = BTreeMap::new();
    for &provider in CredentialProvider::SEARCH_PROVIDERS {
        let cred = by_provider.get(&provider).copied().flatten();
        let name = provider.as_str();
        let entry = health.get(name);
        let current_fp = cred.map(|r| key_fingerprint(r.value.as_str()));
        let cooldown_remaining_secs = entry
            .filter(|e| {
                e.cooldown_until_epoch_secs > now_secs
                    && is_cooldown_active(e, current_fp.as_deref(), now_secs)
            })
            .map_or(0, |e| e.cooldown_until_epoch_secs.saturating_sub(now_secs));
        let budget = ConcreteProvider::from_credential(provider).and_then(|c| {
            let cost = budget::estimated_cost(c, 10, &default_opts);
            config.view(c, current_fp.as_deref(), cost, now_secs).1
        });
        statuses.insert(
            name.to_string(),
            SearchProviderStatus {
                configured: cred.is_some(),
                source: cred.map(|r| r.source),
                cooldown_remaining_secs,
                month_requests: entry.map_or(0, |e| e.month_requests),
                last_error_status: entry.and_then(|e| e.last_error_status),
                budget,
            },
        );
    }
    Ok(statuses)
}

pub use crate::policy::source::{
    exclude_site_constraints, normalize_site, normalize_sites, site_constraints,
};

/// Whether `published_date` carries a parseable ISO calendar date strictly before `after`.
/// Undated results (`None`) and non-ISO labels return `false` so they are never dropped.
pub(crate) fn published_date_before(published_date: Option<&str>, after: &str) -> bool {
    published_date
        .and_then(|raw| raw.trim().get(..10))
        .is_some_and(|prefix| crate::calendar::is_iso_date(prefix) && prefix < after)
}

fn warn_site_drops(site: &str, dropped: usize) {
    if dropped > 0 {
        crate::log::warn!(
            "dropped {dropped} search result(s) outside site:{site} that the provider returned anyway"
        );
    }
}

pub fn build_effective_query(query: &str, site: Option<&str>) -> String {
    match site.map(normalize_sites).unwrap_or_default().as_slice() {
        [] => query.to_string(),
        [single] => format!("site:{single} {}", query.trim()),
        many => {
            let clauses: Vec<_> = many.iter().map(|s| format!("site:{s}")).collect();
            format!("({}) {}", clauses.join(" OR "), query.trim())
        }
    }
}

/// Builds the engine-facing query string with `--site`, `--exclude-site`, and `--after` operators
/// appended for web search engines that accept inline query operators.
pub(crate) fn build_filtered_query(
    query: &str,
    site: Option<&str>,
    exclude_site: Option<&str>,
    after: Option<&str>,
) -> String {
    let mut out = build_effective_query(query, site);
    if let Some(raw_ex) = exclude_site {
        let lower = out.to_ascii_lowercase();
        for op in normalize_sites(raw_ex)
            .into_iter()
            .map(|ex| format!("-site:{ex}"))
        {
            if !lower.contains(&op.to_ascii_lowercase()) {
                out.push(' ');
                out.push_str(&op);
            }
        }
    }
    if let Some(date) = after.filter(|_| {
        !out.split_whitespace()
            .any(|t| t.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("after:")))
    }) {
        out.push_str(" after:");
        out.push_str(date);
    }
    out
}

/// Derives a clean extraction focus topic from a search query by stripping search-engine
/// operators (`site:`, `-site:`, `after:`, `before:`, `filetype:`, `ext:`, `inurl:`, `intitle:`)
/// and any dangling boolean joiners (`OR` / `AND`) left behind.
pub fn derive_read_focus(query: &str) -> Option<String> {
    const OPERATORS: &[&str] = &[
        "site:",
        "-site:",
        "after:",
        "before:",
        "filetype:",
        "ext:",
        "inurl:",
        "intitle:",
    ];
    let mut tokens = Vec::new();
    let mut stripped_any = false;
    for raw in query.split_whitespace() {
        let core = raw.trim_matches(|c| matches!(c, '(' | ')'));
        if core.is_empty() {
            continue;
        }
        let lower = core.to_ascii_lowercase();
        if OPERATORS.iter().any(|op| lower.starts_with(op)) {
            stripped_any = true;
        } else if !(stripped_any && matches!(core, "OR" | "AND")) {
            tokens.push(core);
        }
    }
    // Drop leading/trailing dangling boolean operators if an operator preceded or followed them.
    let is_joiner = |t: &&str| matches!(*t, "OR" | "AND");
    let start = tokens.iter().position(|t| !is_joiner(t))?;
    let end = tokens.iter().rposition(|t| !is_joiner(t))?;
    Some(tokens[start..=end].join(" "))
}

/// Resolves positive site constraints for search-and-read, rejecting contradictory or empty
/// combinations of `--site` and inline `site:` operators.
pub fn resolve_search_read_sites(
    query: &str,
    site: Option<&str>,
) -> std::result::Result<Vec<String>, &'static str> {
    let sites = site_constraints(query, site);
    let inline = query.split_whitespace().any(|raw| {
        raw.trim_matches(|c| matches!(c, '(' | ')'))
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case("site:"))
    });
    if (inline && site.is_some()) || ((inline || site.is_some()) && sites.is_empty()) {
        return Err("read_bytes/outline needs an unambiguous site constraint");
    }
    Ok(sites)
}

pub(crate) fn build_brave_search_url_at(
    endpoint: &str,
    query: &str,
    num_results: usize,
    freshness: Option<Freshness>,
    extra_snippets: bool,
) -> String {
    let mut url = format!(
        "{endpoint}?count={num_results}&q={}",
        crate::extract::url::percent_encode(query)
    );
    if let Some(f) = freshness {
        url.push_str("&freshness=");
        url.push_str(f.brave_param());
    }
    if extra_snippets {
        url.push_str("&extra_snippets=true");
    }
    url
}

pub fn build_brave_search_url(
    query: &str,
    num_results: usize,
    freshness: Option<Freshness>,
    extra_snippets: bool,
) -> String {
    build_brave_search_url_at(
        BRAVE_SEARCH_ENDPOINT,
        query,
        num_results,
        freshness,
        extra_snippets,
    )
}

pub(crate) fn build_ddg_search_url_at(
    endpoint: &str,
    query: &str,
    freshness: Option<Freshness>,
) -> String {
    let mut url = format!(
        "{endpoint}?q={}",
        crate::extract::url::percent_encode(query)
    );
    if let Some(f) = freshness {
        url.push_str("&df=");
        url.push_str(f.ddg_param());
    }
    url
}

pub fn build_ddg_search_url(query: &str, freshness: Option<Freshness>) -> String {
    build_ddg_search_url_at(DDG_SEARCH_ENDPOINT, query, freshness)
}

/// Strict lexical needle detector on raw `query` (never `effective_query` with `site:`).
pub fn is_lexical_needle(raw_query: &str) -> bool {
    has_non_empty_quoted_phrase(raw_query)
        || has_scope_operator(raw_query)
        || has_error_or_hex_token(raw_query)
        || has_path_or_namespace_token(raw_query)
        || has_diagnostic_token(raw_query)
}

/// POSIX/Node error names an agent pastes from a failure; matched exactly, since a general
/// `E[A-Z]+` rule would also catch ordinary capitalized words such as `ERROR` or `EMAIL`.
const ERRNO_NAMES: &[&str] = &[
    "EACCES",
    "EADDRINUSE",
    "EADDRNOTAVAIL",
    "EAGAIN",
    "EBADF",
    "EBUSY",
    "ECANCELED",
    "ECONNABORTED",
    "ECONNREFUSED",
    "ECONNRESET",
    "EDQUOT",
    "EEXIST",
    "EHOSTUNREACH",
    "EINVAL",
    "EISDIR",
    "ELOOP",
    "EMFILE",
    "ENAMETOOLONG",
    "ENETUNREACH",
    "ENFILE",
    "ENOENT",
    "ENOMEM",
    "ENOSPC",
    "ENOTDIR",
    "ENOTEMPTY",
    "ENOTFOUND",
    "ENOTSUP",
    "EPERM",
    "EPIPE",
    "EPROTO",
    "EROFS",
    "ESRCH",
    "ETIMEDOUT",
    "EXDEV",
];

/// Tokens that name one specific failure, so an exact-match index serves them best: errno
/// names, CVE ids, compiler diagnostic codes (`TS2345`, `LNK2019`, `C2065`), exception
/// type names (`TypeError`, `java.lang.NullPointerException`), and `file.ext:line`.
fn has_diagnostic_token(query: &str) -> bool {
    query.split_whitespace().any(|raw| {
        let token = raw.trim_matches(|c: char| "(),;'\"[]?!`".contains(c));
        let bare = token.trim_end_matches(':');
        ERRNO_NAMES.contains(&bare)
            || is_cve_id(bare)
            || is_diagnostic_code(bare)
            || is_exception_name(bare)
            || is_file_line(token)
    })
}

fn is_cve_id(token: &str) -> bool {
    let Some(rest) = token
        .get(..4)
        .filter(|p| p.eq_ignore_ascii_case("cve-"))
        .and(token.get(4..))
    else {
        return false;
    };
    rest.split_once('-').is_some_and(|(y, id)| {
        y.len() == 4 && id.len() >= 4 && y.bytes().chain(id.bytes()).all(|b| b.is_ascii_digit())
    })
}

/// One to three capitals then exactly four digits: `C2065`, `TS2345`, `LNK2019`, `SC2086`.
fn is_diagnostic_code(token: &str) -> bool {
    let letters = token.bytes().take_while(u8::is_ascii_uppercase).count();
    (1..=3).contains(&letters)
        && token.len() == letters + 4
        && token.bytes().skip(letters).all(|b| b.is_ascii_digit())
}

/// A type name ending in `Error`, `Exception` or `Warning` with a capitalized stem, optionally
/// package-qualified: `TypeError`, `ModuleNotFoundError`, `java.lang.NullPointerException`.
fn is_exception_name(token: &str) -> bool {
    let name = token.rsplit('.').next().unwrap_or(token);
    ["Error", "Exception", "Warning"].iter().any(|suffix| {
        name.strip_suffix(suffix).is_some_and(|s| {
            s.starts_with(|c: char| c.is_ascii_uppercase())
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    })
}

/// `main.rs:42`, `src/lib.rs:10:5`: a file name with a lettered extension, then a line number.
fn is_file_line(token: &str) -> bool {
    token.split_once(':').is_some_and(|(file, line)| {
        file.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && (1..=5).contains(&ext.len())
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                && ext.bytes().any(|b| b.is_ascii_alphabetic())
                && line.starts_with(|c: char| c.is_ascii_digit())
        })
    })
}

fn has_non_empty_quoted_phrase(query: &str) -> bool {
    let mut rest = query;
    while let Some((_, after)) = rest.split_once('"') {
        let Some((inner, tail)) = after.split_once('"') else {
            break;
        };
        if inner.chars().next().is_some_and(|c| !c.is_whitespace()) {
            return true;
        }
        rest = tail;
    }
    false
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_scope_operator(query: &str) -> bool {
    let b = query.as_bytes();
    b.windows(4)
        .any(|w| w[1] == b':' && w[2] == b':' && is_ascii_word(w[0]) && is_ascii_word(w[3]))
}

fn has_error_or_hex_token(query: &str) -> bool {
    query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| {
            let b = tok.as_bytes();
            (b.len() == 5 && b[0] == b'E' && b[1..].iter().all(u8::is_ascii_digit))
                || (b.len() >= 6
                    && b.starts_with(b"ERR_")
                    && b[4..]
                        .iter()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_'))
                || (b.len() >= 4
                    && b.starts_with(b"0x")
                    && b[2..].iter().all(u8::is_ascii_hexdigit))
        })
}

const PROSE_SLASH_PAIRS: &[&str] = &[
    "pros/cons",
    "and/or",
    "ci/cd",
    "true/false",
    "yes/no",
    "read/write",
    "input/output",
    "either/or",
    "his/her",
    "he/she",
    "w/o",
    "n/a",
    "a/b",
    "on/off",
    "up/down",
    "in/out",
    "client/server",
    "front/back",
    "before/after",
    "pass/fail",
    "win/lose",
    "async/await",
    "tcp/ip",
    "tcp/udp",
    "i/o",
    "ui/ux",
    "http/https",
    "get/set",
    "request/response",
];

fn has_path_or_namespace_token(query: &str) -> bool {
    query.split_whitespace().any(|raw_word| {
        let token = raw_word.trim_matches(|c: char| "(),;'\"[]?!:".contains(c));
        if !token.contains('/') {
            return false;
        }
        let lower = token.to_ascii_lowercase();
        // Protocol versions (`HTTP/2`, `HTTP/1.1`) read as prose, not a path.
        if PROSE_SLASH_PAIRS.contains(&lower.as_str()) || lower.starts_with("http/") {
            return false;
        }
        let mut segs = token.split('/').filter(|s| !s.is_empty());
        let (Some(first), Some(second)) = (segs.next(), segs.next()) else {
            return false;
        };
        // Exclude pure numeric dates (2026/11, 2026/11/26) and ratios (50/50, 24/7).
        !std::iter::once(first)
            .chain(std::iter::once(second))
            .chain(segs)
            .all(|seg| seg.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn auto_candidate_order(raw_query: &str, options: &SearchOptions) -> [ConcreteProvider; 8] {
    use ConcreteProvider::*;
    match (
        options.mode,
        is_lexical_needle(raw_query),
        options.extra_snippets,
    ) {
        (SearchMode::Semantic, _, _) => [
            Exa, Parallel, Tavily, Firecrawl, Brave, Serper, Searxng, DuckDuckGo,
        ],
        // An exact query that also wants extra snippets: providers that return none go last.
        (SearchMode::Exact, _, true) | (SearchMode::Auto, true, true) => [
            Serper, Brave, Parallel, Tavily, Exa, Searxng, Firecrawl, DuckDuckGo,
        ],
        (SearchMode::Exact, _, false) | (SearchMode::Auto, true, false) => [
            Searxng, Serper, Brave, Firecrawl, Parallel, Tavily, Exa, DuckDuckGo,
        ],
        (SearchMode::Auto, false, true) => [
            Brave, Parallel, Tavily, Exa, Serper, Firecrawl, Searxng, DuckDuckGo,
        ],
        (SearchMode::Auto, false, false) => [
            Searxng, Brave, Serper, Parallel, Firecrawl, Tavily, Exa, DuckDuckGo,
        ],
    }
}

/// Resolved search credentials and their key fingerprints, read once per search.
type SearchCredentials = (
    BTreeMap<ConcreteProvider, ResolvedCredential>,
    BTreeMap<ConcreteProvider, String>,
);

/// How long a long-lived process (the MCP server) reuses resolved credentials. The cache is
/// also dropped whenever a credential file, a credential variable or the state dir changes.
const CREDENTIAL_CACHE_TTL: Duration = Duration::from_secs(300);

struct CachedCredentials {
    fingerprint: u64,
    at: Instant,
    value: Arc<SearchCredentials>,
}

static CREDENTIAL_CACHE: Mutex<Option<CachedCredentials>> = Mutex::new(None);

/// A hash of everything credential resolution reads: the state dir, the stored files'
/// identity and timestamps, and the provider and bundle variables. Values are
/// hashed, never kept. Atomic replacement can preserve both size and mtime.
fn credential_inputs_fingerprint(state_dir: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    state_dir.hash(&mut h);
    for name in ["credentials.enc", "credentials.json"] {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(state_dir.join(name))
            .map(|m| {
                (
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                )
            })
            .map_err(|e| e.kind())
            .hash(&mut h);
    }
    for p in CredentialProvider::SEARCH_PROVIDERS {
        std::env::var_os(p.env_var()).hash(&mut h);
    }
    [auth::bundle::BUNDLE_ENV, "PLEB_NO_KEYCHAIN"]
        .into_iter()
        .for_each(|n| std::env::var_os(n).hash(&mut h));
    h.finish()
}

/// [`resolve_all_credentials`], reused for a few minutes while its inputs are unchanged, so
/// a long-lived MCP server does not unlock the Keychain vault on every search.
fn cached_credentials(state_dir: &Path, fingerprint: u64) -> Result<Arc<SearchCredentials>> {
    let mut cache = CREDENTIAL_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = cache
        .as_ref()
        .filter(|c| c.fingerprint == fingerprint && c.at.elapsed() < CREDENTIAL_CACHE_TTL)
    {
        return Ok(Arc::clone(&cached.value));
    }
    let value = Arc::new(resolve_all_credentials(state_dir)?);
    anyhow::ensure!(
        credential_inputs_fingerprint(state_dir) == fingerprint,
        "search credentials changed during resolution"
    );
    *cache = Some(CachedCredentials {
        fingerprint,
        at: Instant::now(),
        value: Arc::clone(&value),
    });
    Ok(value)
}

fn resolve_all_credentials(state_dir: &Path) -> Result<SearchCredentials> {
    let resolved = auth::resolve_credentials(state_dir, CredentialProvider::SEARCH_PROVIDERS)?;
    Ok(map_search_credentials(&resolved))
}

fn map_search_credentials(
    resolved: &BTreeMap<CredentialProvider, ResolvedCredential>,
) -> SearchCredentials {
    let (mut creds, mut fingerprints) = (BTreeMap::new(), BTreeMap::new());
    for (&cp, cred) in resolved {
        let Some(provider) = ConcreteProvider::from_credential(cp) else {
            continue;
        };
        fingerprints.insert(provider, key_fingerprint(cred.value.as_str()));
        creds.insert(
            provider,
            ResolvedCredential {
                provider: cred.provider,
                value: auth::SecretString::new(cred.value.as_str()),
                source: cred.source,
            },
        );
    }
    (creds, fingerprints)
}

/// Where a search credential comes from and what `auto` routing uses it for.
pub struct ProviderGuide {
    /// Names the action at `obtain_url`: getting an API key, or setting up an instance.
    pub obtain_label: &'static str,
    pub obtain_url: &'static str,
    pub role: &'static str,
}

pub const fn provider_guide(provider: CredentialProvider) -> Option<ProviderGuide> {
    let (obtain_url, role) = match provider {
        CredentialProvider::Brave => (
            "https://brave.com/search/api/",
            "independent web index; first choice with --extra-snippets",
        ),
        CredentialProvider::Tavily => (
            "https://app.tavily.com/",
            "research-oriented results; strong for semantic queries",
        ),
        CredentialProvider::Serper => (
            "https://serper.dev/",
            "Google results; strong for exact phrases and error codes; free credits are a one-time signup pool",
        ),
        CredentialProvider::Exa => (
            "https://dashboard.exa.ai/api-keys",
            "neural index; first choice for --mode semantic; $10 of free credits each month",
        ),
        CredentialProvider::Firecrawl => (
            "https://www.firecrawl.dev/app/api-keys",
            "Google-style index with search operators; 1,000 free credits/month (2 per 10 results)",
        ),
        CredentialProvider::Parallel => (
            "https://platform.parallel.ai/",
            "web index with dense excerpts; $5/month free with a payment card (5,000 fast searches; plus $20 signup credits)",
        ),
        CredentialProvider::Searxng => (
            "https://docs.searxng.org/admin/installation.html",
            "base URL of a self-hosted SearXNG instance; first choice for exact and general queries",
        ),
        _ => return None,
    };
    let obtain_label = if matches!(provider, CredentialProvider::Searxng) {
        "Set up an instance"
    } else {
        "Get a key"
    };
    Some(ProviderGuide {
        obtain_label,
        obtain_url,
        role,
    })
}

/// Sends one single-result query through `provider` with its resolved credential and returns
/// the result count; failures carry the provider's own error and enter the usual cooldown.
pub async fn verify_provider(ctx: &RuntimeContext, provider: CredentialProvider) -> Result<usize> {
    let concrete = ConcreteProvider::from_credential(provider)
        .with_context(|| format!("{} is not a search provider", provider.as_str()))?;
    let options = SearchOptions {
        limit: "1".parse().expect("1 is within the search limit"),
        budget: Some(BudgetPolicy::Ignore),
        no_cache: true,
        ..Default::default()
    };
    let endpoints = ProviderEndpoints::default();
    let (inputs, explicit_cred) = run_state_task(ctx, move |dir| {
        Ok((
            credential_inputs_fingerprint(dir),
            resolve_explicit_credential_pair(dir, concrete, None)?,
        ))
    })
    .await?;
    let call = SearchCall {
        check: DispatchCheck::new(inputs, None, false),
        policy_override: Some(BudgetPolicy::Ignore),
        runtime: ctx,
        query: "rust programming language",
        count: 1,
        options: &options,
        endpoints: &endpoints,
    };
    let resp = search_explicit(
        &call,
        concrete,
        explicit_cred.resolve(concrete, None),
        &mut Vec::new(),
    )
    .await?;
    Ok(resp.results.len())
}

enum ExplicitCredential {
    None,
    Shared(Option<String>),
    Owned(ResolvedCredential, String),
}

impl ExplicitCredential {
    fn fingerprint(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Shared(fp) => fp.as_deref(),
            Self::Owned(_, fp) => Some(fp.as_str()),
        }
    }

    fn resolve<'a>(
        &'a self,
        provider: ConcreteProvider,
        shared: Option<&'a SearchCredentials>,
    ) -> (Option<&'a ResolvedCredential>, Option<String>) {
        match self {
            Self::None => (None, None),
            Self::Shared(fp) => (
                shared.and_then(|(creds, _)| creds.get(&provider)),
                fp.clone(),
            ),
            Self::Owned(cred, fp) => (Some(cred), Some(fp.clone())),
        }
    }
}

fn resolve_explicit_credential_pair(
    state_dir: &Path,
    provider: ConcreteProvider,
    shared: Option<&SearchCredentials>,
) -> Result<ExplicitCredential> {
    let Some(cp) = provider.credential_provider() else {
        return Ok(ExplicitCredential::None);
    };
    if let Some((creds, fps)) = shared {
        if let Some(found) = creds.get(&provider) {
            let fp = fps
                .get(&provider)
                .cloned()
                .or_else(|| Some(key_fingerprint(found.value.as_str())));
            return Ok(ExplicitCredential::Shared(fp));
        }
    }
    let cred = auth::resolve_credential(state_dir, cp)?.ok_or_else(|| {
        anyhow::anyhow!(
            "{} is not configured (set {} or run `pleb auth set {}`)",
            provider.as_str(),
            cp.env_var(),
            cp.as_str()
        )
    })?;
    let fp = key_fingerprint(cred.value.as_str());
    Ok(ExplicitCredential::Owned(cred, fp))
}

/// The search may have waited for pacing since its first cache lookup.
/// All federated slots share one final cache decision before the first
/// metered reservation. Each reservation still validates credential inputs.
struct DispatchCheck {
    inputs: u64,
    cache: Option<(String, u64)>,
    require_verified_public: bool,
    decision: OnceLock<Option<SearchResponse>>,
}

impl DispatchCheck {
    fn new(inputs: u64, cache: Option<(String, u64)>, require_verified_public: bool) -> Arc<Self> {
        Arc::new(Self {
            inputs,
            cache,
            require_verified_public,
            decision: OnceLock::new(),
        })
    }

    #[cfg(test)]
    fn uncacheable(dir: &Path) -> Arc<Self> {
        Self::new(credential_inputs_fingerprint(dir), None, false)
    }

    fn under_lock(&self, dir: &Path) -> Result<()> {
        anyhow::ensure!(
            credential_inputs_fingerprint(dir) == self.inputs,
            "search credentials changed before dispatch"
        );
        if let Some((key, generation)) = &self.cache {
            if self.decision.get().is_none()
                && state::current_search_generation(dir)? == *generation
            {
                if let Some(hit) = cache::lookup_locked(
                    dir,
                    key,
                    now_unix_secs(),
                    false,
                    self.require_verified_public,
                ) {
                    let _ = self.decision.set(Some(hit));
                }
            }
            anyhow::ensure!(self.cached().is_none(), "cached result available");
        }
        Ok(())
    }

    fn reserved(&self) {
        // From the first successful reservation onward, preserve the actual
        // provider attempts and their receipts, even if the cache fills later.
        let _ = self.decision.set(None);
    }

    fn cached(&self) -> Option<&SearchResponse> {
        self.decision.get().and_then(Option::as_ref)
    }
}

struct SearchCall<'a> {
    check: Arc<DispatchCheck>,
    /// None means re-read the saved policy at the point of admission.
    policy_override: Option<BudgetPolicy>,
    runtime: &'a RuntimeContext,
    query: &'a str,
    count: usize,
    options: &'a SearchOptions,
    endpoints: &'a ProviderEndpoints,
}

struct ProviderAuth<'a> {
    creds: &'a BTreeMap<ConcreteProvider, ResolvedCredential>,
    fingerprints: &'a BTreeMap<ConcreteProvider, String>,
}

struct SearchTelemetry<'a> {
    mode: SearchModeKind,
    query: &'a str,
    options: &'a SearchOptions,
    response: Option<&'a SearchResponse>,
    attempts: Vec<crate::history::SearchAttemptRecord>,
    cached: bool,
    timing_ms: u64,
    error_kind: Option<String>,
}

async fn record_search_telemetry(
    ctx: &RuntimeContext,
    hist_ticket: crate::history::HistoryTicket,
    t: SearchTelemetry<'_>,
) -> Option<String> {
    record_stats_async(
        ctx,
        StatsEvent::SearchQuery {
            surface: ctx.config.caller_surface,
            mode: t.mode,
            ok: t.response.is_some(),
            cached: t.cached,
            timing_ms: t.timing_ms,
            paced_ms: t.response.map_or(0, |r| r.paced_ms),
            collapsed_duplicates: t.response.map_or(0, |r| r.collapsed_duplicates as u64),
            fallback_from: t
                .response
                .map(|r| r.fallback_from.iter().map(|e| e.provider.clone()).collect())
                .unwrap_or_default(),
        },
    )
    .await;
    if !hist_ticket.is_enabled() {
        return None;
    }
    let obs = build_search_history_observation(t);
    ctx.record_history_with_ticket_async(hist_ticket, move |rec| rec.record_search(&obs))
        .await
}

fn retain_filtered_count(
    results: &mut Vec<SearchResult>,
    keep: impl FnMut(&SearchResult) -> bool,
) -> usize {
    let before = results.len();
    results.retain(keep);
    before - results.len()
}

/// Moves results that share at least a quarter of the query's words ahead of any social post that
/// outranked them. Everything else keeps provider order, so a weak match never displaces a post.
/// A site constraint or a query naming the platform means its posts are wanted.
fn demote_social_results(query: &str, sites: &[String], results: &mut [SearchResult]) {
    if !sites.is_empty() {
        return;
    }
    let query = query.to_ascii_lowercase();
    let named = |name: &str| {
        query
            .split(|c: char| !c.is_alphanumeric() && c != '.')
            .any(|word| word.trim_matches('.') == name)
    };
    let demoted: Vec<String> = SOCIAL_HOSTS
        .iter()
        .filter(|(_, names)| !names.iter().any(|name| named(name)))
        .map(|(host, _)| (*host).to_string())
        .collect();
    let social = |r: &SearchResult| crate::policy::result_matches_any_site(&r.url, &demoted);
    let Some(first) = results.iter().position(social) else {
        return;
    };
    let wanted = significant_title_tokens(&normalize_dedup_text(&query));
    results[first..].sort_by_cached_key(|r| {
        let text = normalize_dedup_text(&format!("{} {}", r.title, r.snippet));
        let shared = wanted
            .intersection(&significant_title_tokens(&text))
            .count();
        social(r) || shared == 0 || shared * 4 < wanted.len()
    });
}

fn apply_post_filters_and_dedup(
    query: &str,
    options: &SearchOptions,
    count: usize,
    response: &mut SearchResponse,
) {
    let read = options.read_results;
    let sites = site_constraints(query, options.site.as_deref());
    if !sites.is_empty() {
        let dropped = retain_filtered_count(&mut response.results, |r| {
            if read {
                crate::policy::in_any_read_scope(&r.url, &sites)
            } else {
                crate::policy::result_matches_any_site(&r.url, &sites)
            }
        });
        response.site_dropped_results = response.site_dropped_results.saturating_add(dropped);
        warn_site_drops(&sites.join(","), dropped);
    }
    let exclude_sites = exclude_site_constraints(query, options.exclude_site.as_deref());
    if !exclude_sites.is_empty() {
        let dropped = retain_filtered_count(&mut response.results, |r| {
            !crate::policy::result_matches_any_site(&r.url, &exclude_sites)
        });
        response.site_dropped_results = response.site_dropped_results.saturating_add(dropped);
    }
    if let Some(after) = options.after.as_deref() {
        response
            .results
            .retain(|r| !published_date_before(r.published_date.as_deref(), after));
    }
    demote_social_results(query, &sites, &mut response.results);
    let collapsed = if read {
        // Preserve document diversity while allowing up to MAX_ANCHORS_PER_PAGE distinct
        // validated `#anchor` targets per page without letting one anchor-dense page
        // crowd out distinct pages/domains (`docs/89` §4.4).
        retain_read_results_with_anchor_budget(&mut response.results, count)
    } else {
        let (deduped, duplicates) = deduplicate_sanitized_search_results(
            std::mem::take(&mut response.results),
            count,
            options.extra_snippets,
        );
        response.results = deduped;
        duplicates
    };
    for result in &mut response.results {
        result.snippet = bounded_snippet(&result.snippet);
        result.annotate_image_url();
    }
    response.collapsed_duplicates = collapsed;
}

pub async fn search(
    ctx: &RuntimeContext,
    query: &str,
    options: &SearchOptions,
) -> Result<SearchResponse> {
    search_with_endpoints(ctx, query, options, &ProviderEndpoints::live()).await
}

/// Validated single-site target eligible for cached site-native docs-index augmentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteProbeTarget {
    pub host: String,
    pub path_prefix: Option<String>,
    pub clean_query: String,
}

/// Strictly parses a single-site target from `options.site` and inline `site:` tokens,
/// rejecting userinfo, non-default ports, `?`, `#`, wildcards, private/loopback hosts
/// (unless `allow_local_for_tests`), exclusion/recency/inline-operator conflicts, and
/// non-`Auto` providers (`docs/89` §6.3).
pub fn parse_site_probe_target(
    query: &str,
    options: &SearchOptions,
    allow_local_for_tests: bool,
) -> Option<SiteProbeTarget> {
    if options.provider != SearchProvider::Auto
        || options.no_site_index
        || options.exclude_site.is_some()
        || options.after.is_some()
        || options.freshness.is_some()
    {
        return None;
    }

    let mut raw_sites: Vec<String> = Vec::new();
    if let Some(ref s) = options.site {
        for part in s.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                raw_sites.push(trimmed.to_string());
            }
        }
    }

    let mut clean_terms: Vec<&str> = Vec::new();
    for tok in query.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if lower.starts_with("-site:")
            || lower.starts_with("after:")
            || lower.starts_with("before:")
            || lower.starts_with("filetype:")
            || lower.starts_with("ext:")
            || lower.starts_with("inurl:")
            || lower.starts_with("intitle:")
        {
            return None;
        }
        if let Some(rest) = tok
            .strip_prefix("site:")
            .or_else(|| tok.strip_prefix("SITE:"))
            .or_else(|| lower.starts_with("site:").then(|| &tok[5..]))
        {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                return None;
            }
            raw_sites.push(trimmed.to_string());
        } else {
            clean_terms.push(tok);
        }
    }

    let clean_query = clean_terms.join(" ");
    if clean_query.trim().is_empty() || raw_sites.is_empty() {
        return None;
    }
    // Require exactly one distinct target.
    let first = raw_sites[0].to_ascii_lowercase();
    if raw_sites.iter().any(|s| s.to_ascii_lowercase() != first) {
        return None;
    }

    let raw = raw_sites[0].trim();
    if raw.contains('@')
        || raw.contains('?')
        || raw.contains('#')
        || raw.contains('*')
        || raw.chars().any(char::is_whitespace)
    {
        return None;
    }
    let stripped = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    if stripped.is_empty() || stripped.starts_with('/') {
        return None;
    }
    let (authority, path_rest) = match stripped.split_once('/') {
        Some((a, p)) => (a, Some(format!("/{p}"))),
        None => (stripped, None),
    };
    let (host, has_port) = if authority.starts_with('[') {
        return None;
    } else if let Some((h, port_str)) = authority.split_once(':') {
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (h, true)
    } else {
        (authority, false)
    };
    if host.is_empty() {
        return None;
    }
    let host_lower = host.to_ascii_lowercase();
    let is_local = crate::policy::is_local_or_private_host(&host_lower);
    if is_local && !allow_local_for_tests {
        return None;
    }
    if has_port && !(is_local && allow_local_for_tests) {
        return None;
    }
    let path_prefix = path_rest.filter(|p| p != "/");
    Some(SiteProbeTarget {
        host: host_lower,
        path_prefix,
        clean_query,
    })
}

pub async fn search_with_endpoints(
    ctx: &RuntimeContext,
    query: &str,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
) -> Result<SearchResponse> {
    let start = Instant::now();
    let count = options.limit.as_usize();
    // One blocking batch serves the saved budget policy, credential resolution (a Keychain
    // round trip when the vault is in use), usage refresh, and the pre-acquisition history
    // ticket off the async workers.
    let explicit_provider = options.provider.concrete();
    let policy_override = if explicit_provider.is_some() {
        Some(BudgetPolicy::Ignore)
    } else {
        options.budget
    };
    let needs_saved_budget = policy_override.is_none();
    let capture_hist = ctx.history_recording_allowed();
    let state_dir = ctx.config.state_dir.clone();
    let (resolved, explicit_cred, hist_ticket, saved_budget, inputs) = ctx
        .spawn_blocking_tracked(move || {
            let saved_budget = needs_saved_budget.then(|| budget::saved_policy(&state_dir));
            let hist_ticket = if capture_hist {
                crate::history::capture_history_ticket(&state_dir)
            } else {
                crate::history::HistoryTicket::DISABLED
            };
            let inputs = credential_inputs_fingerprint(&state_dir);
            let resolved = cached_credentials(&state_dir, inputs);
            let explicit_cred = explicit_provider.map(|concrete| {
                let shared = resolved.as_ref().ok().map(Arc::as_ref);
                resolve_explicit_credential_pair(&state_dir, concrete, shared)
            });
            (resolved, explicit_cred, hist_ticket, saved_budget, inputs)
        })
        .await
        .context("search credential resolution task failed")?;
    let resolved_options;
    let options = if let Some(policy) = saved_budget.transpose()? {
        resolved_options = SearchOptions {
            budget: Some(policy),
            ..options.clone()
        };
        &resolved_options
    } else {
        options
    };
    let shared: Option<Arc<SearchCredentials>> = match options.provider {
        SearchProvider::Auto | SearchProvider::Federated => Some(resolved?),
        // An explicit provider only needs its own key; a broken unrelated one must not fail it.
        _ => resolved.ok(),
    };
    let mode = match options.provider {
        SearchProvider::Auto => SearchModeKind::Auto,
        SearchProvider::Federated => SearchModeKind::Federated,
        _ => SearchModeKind::Explicit,
    };

    // Inspect cached/passively-hinted docs index for eligible `--site` Auto queries (zero cold probes).
    let site_probe = (!ctx.config.proxy.is_active())
        .then(|| {
            parse_site_probe_target(query, options, ctx.config.allow_local_page_cache_for_tests)
        })
        .flatten();
    let require_verified_public =
        ctx.config.mcp_public_only && !ctx.config.allow_local_page_cache_for_tests;
    let proxy_key = crate::net_identity::storage_key(ctx.config.proxy.explicit_url());
    let cached_site_hint = if let Some(ref probe) = site_probe {
        let host = probe.host.clone();
        let path_prefix = probe.path_prefix.clone();
        let docs_cache = ctx.docs_index_cache.clone();
        let pk = proxy_key.clone();
        ctx.spawn_blocking_tracked(move || {
            crate::docs_index::inspect_site_index_fingerprint_sync(
                &docs_cache,
                &pk,
                &host,
                path_prefix.as_deref(),
                require_verified_public,
            )
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let cache_enabled = !options.no_cache && !cache::search_cache_disabled_by_env();
    let cache_key = cache_enabled.then(|| {
        let mut fps: BTreeMap<ConcreteProvider, String> = shared
            .as_deref()
            .map(|(_, fingerprints)| fingerprints.clone())
            .unwrap_or_default();
        if let (Some(concrete), Some(Ok(cred))) = (explicit_provider, explicit_cred.as_ref()) {
            if let Some(fp) = cred.fingerprint() {
                fps.entry(concrete).or_insert_with(|| fp.to_string());
            }
        }
        cache::compute_cache_key_with_site_index(
            query,
            options,
            endpoints,
            &fps,
            providers::exa_search_type(),
            providers::parallel_search_mode(),
            &proxy_key,
            cached_site_hint.as_ref().map(|(_, fp)| fp.as_str()),
        )
    });

    let (initial_hit, cache) = if let Some(key) = cache_key {
        let req_pub = require_verified_public;
        run_state_task(ctx, move |dir| {
            let (hit, generation) =
                cache::lookup_cached_search_with_generation(dir, &key, now_unix_secs(), req_pub)?;
            Ok((hit, Some((key, generation))))
        })
        .await?
    } else {
        (None, None)
    };
    let call = SearchCall {
        check: DispatchCheck::new(inputs, cache, require_verified_public),
        policy_override,
        runtime: ctx,
        query,
        count: count.max(MIN_PROVIDER_RESULTS),
        options,
        endpoints,
    };
    let mut recorded_attempts: Vec<crate::history::SearchAttemptRecord> = Vec::new();
    let mut derivative_ttl_cap: Option<u64> = None;
    let mut derivative_cacheable = true;
    let mut derivative_verified_public = true;

    let dispatch_res = if let Some(hit) = initial_hit {
        Ok(hit)
    } else {
        let docs_outcome =
            if let (Some(ref probe), Some((ref hint, _))) = (&site_probe, &cached_site_hint) {
                crate::docs_index::query_cached_docs_index_for_search(
                    ctx,
                    hint,
                    &probe.clean_query,
                    count.max(MIN_PROVIDER_RESULTS),
                    probe.path_prefix.as_deref(),
                    options.no_cache,
                )
                .await
                .filter(|o| !o.candidates.is_empty())
            } else {
                None
            };

        let docs_search_results: Vec<SearchResult> = docs_outcome
            .as_ref()
            .map(|o| {
                o.candidates
                    .iter()
                    .map(|c| SearchResult {
                        title: c.title.clone(),
                        url: c.url.clone(),
                        snippet: c.snippet.clone(),
                        published_date: None,
                        extra_snippets: Vec::new(),
                        alternate_urls: Vec::new(),
                        is_image: false,
                        note: None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        if let Some(ref outcome) = docs_outcome {
            derivative_cacheable &= outcome.cacheable_derivative;
            derivative_verified_public &= outcome.verified_public_egress;
            derivative_ttl_cap = Some(outcome.remaining_ttl_secs);
        }

        let has_active_keyed_provider = if let Some((creds, fps)) = shared.as_deref() {
            let keyed_intent: Vec<ConcreteProvider> = auto_candidate_order(query, options)
                .into_iter()
                .filter(|&p| p != ConcreteProvider::DuckDuckGo && creds.contains_key(&p))
                .collect();
            if keyed_intent.is_empty() {
                false
            } else if options.budget == Some(BudgetPolicy::FreeOnly) {
                evaluate_budget_plan(
                    ctx,
                    &keyed_intent,
                    fps,
                    count.max(MIN_PROVIDER_RESULTS),
                    options,
                )
                .await
                .is_ok_and(|plan| !plan.ranked.is_empty())
            } else {
                true
            }
        } else {
            false
        };

        let short_circuit_web = docs_outcome.as_ref().is_some_and(|outcome| {
            !docs_search_results.is_empty()
                && (outcome.exact_symbol_match || !has_active_keyed_provider)
        });

        if short_circuit_web {
            let outcome = docs_outcome.expect("checked above");
            let mut resp = SearchResponse::from_dispatch(
                "docs_index",
                vec!["docs_index"],
                docs_search_results,
                0,
                0,
                Vec::new(),
            );
            resp.site_source = Some(outcome.format.as_str().to_string());
            Ok(resp)
        } else {
            let dispatch = async {
                match options.provider {
                    SearchProvider::Auto | SearchProvider::Federated => {
                        let (creds, fingerprints) =
                            shared.as_deref().expect("resolved for routing");
                        let auth = ProviderAuth {
                            creds,
                            fingerprints,
                        };
                        if options.provider == SearchProvider::Auto {
                            search_auto(&call, &auth, &mut recorded_attempts).await
                        } else {
                            search_federated(&call, &auth, &mut recorded_attempts).await
                        }
                    }
                    explicit => {
                        let provider = explicit.concrete().expect("explicit provider is concrete");
                        let cred_ref = explicit_cred.expect("explicit credential resolved")?;
                        search_explicit(
                            &call,
                            provider,
                            cred_ref.resolve(provider, shared.as_deref()),
                            &mut recorded_attempts,
                        )
                        .await
                    }
                }
            };
            // Usage refreshes run beside the search and inform the next routing decision only: they may
            // not hold the answer back for more than a short grace once the search itself is done.
            let refresh = match (&endpoints.usage, shared.as_deref()) {
                (Some(usage), Some((creds, fps))) => {
                    BudgetRefresh::stale(ctx, usage, false, creds, fps).await
                }
                _ => BudgetRefresh::default(),
            };
            let refreshing = refresh.run(ctx);
            tokio::pin!(dispatch);
            tokio::pin!(refreshing);
            let mut refreshed = false;
            let web_res = loop {
                tokio::select! {
                    response = &mut dispatch => break response,
                    () = &mut refreshing, if !refreshed => refreshed = true,
                }
            };
            if !refreshed
                && tokio::time::timeout(REFRESH_GRACE, &mut refreshing)
                    .await
                    .is_err()
            {
                refresh.record_unfinished(ctx).await;
            }
            match (web_res, docs_outcome) {
                (Ok(mut web), Some(outcome)) if !docs_search_results.is_empty() => {
                    let web_list = std::mem::take(&mut web.results);
                    web.results = fuse_rrf_with_docs_index(
                        web_list,
                        docs_search_results,
                        options.extra_snippets,
                        options.read_results,
                    );
                    if web.providers_used.is_empty() {
                        web.providers_used.push(web.provider);
                    }
                    if !web.providers_used.contains(&"docs_index") {
                        web.providers_used.push("docs_index");
                    }
                    web.site_source = Some(outcome.format.as_str().to_string());
                    Ok(web)
                }
                (Err(_), Some(outcome)) if !docs_search_results.is_empty() => {
                    let mut resp = SearchResponse::from_dispatch(
                        "docs_index",
                        vec!["docs_index"],
                        docs_search_results,
                        0,
                        0,
                        Vec::new(),
                    );
                    resp.site_source = Some(outcome.format.as_str().to_string());
                    Ok(resp)
                }
                (other, _) => other,
            }
        }
    };
    // A cache hit found at admission stopped every metered slot. Preserve its
    // original provider, filtering and deduplication without republishing it.
    let mut response = match call.check.cached().cloned().map(Ok).unwrap_or(dispatch_res) {
        Ok(resp) => resp,
        Err(err) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            record_search_telemetry(
                ctx,
                hist_ticket,
                SearchTelemetry {
                    mode,
                    query,
                    options,
                    response: None,
                    attempts: recorded_attempts,
                    cached: false,
                    timing_ms,
                    error_kind: Some("search_error".to_string()),
                },
            )
            .await;
            return Err(err);
        }
    };
    if !response.cached {
        apply_post_filters_and_dedup(query, options, count, &mut response);
        response.estimated_credits = Some(
            recorded_attempts
                .iter()
                .fold(0u64, |acc, a| acc.saturating_add(a.estimated_credits)),
        );
        response.surcharge_warning = build_surcharge_warning(&recorded_attempts, count, options);
    } else {
        response.estimated_credits = Some(0);
        response.surcharge_warning = None;
    }
    response.timing_ms = start.elapsed().as_millis() as u64;
    let effective_cache_ttl = if !derivative_cacheable {
        0
    } else if let Some(rem) = derivative_ttl_cap {
        cache::DEFAULT_SEARCH_CACHE_TTL_SECS.min(rem)
    } else {
        cache::DEFAULT_SEARCH_CACHE_TTL_SECS
    };
    let mut response =
        if let (false, Some((key, expected_gen))) = (response.cached, &call.check.cache) {
            if effective_cache_ttl > 0 {
                let expected_gen = *expected_gen;
                let (dir, key_c, shared) = (
                    ctx.config.state_dir.clone(),
                    key.clone(),
                    Arc::new(response),
                );
                let resp_c = Arc::clone(&shared);
                let verified_pub = derivative_verified_public;
                let _ = ctx
                    .spawn_blocking_tracked(move || {
                        cache::store_cached_search_with_generation(
                            &dir,
                            &key_c,
                            &resp_c,
                            effective_cache_ttl,
                            expected_gen,
                            verified_pub,
                        );
                    })
                    .await;
                Arc::unwrap_or_clone(shared)
            } else {
                response
            }
        } else {
            response
        };
    response.history_id = record_search_telemetry(
        ctx,
        hist_ticket,
        SearchTelemetry {
            mode,
            query,
            options,
            response: Some(&response),
            attempts: recorded_attempts,
            cached: response.cached,
            timing_ms: response.timing_ms,
            error_kind: None,
        },
    )
    .await;
    Ok(response)
}

fn build_search_history_observation(t: SearchTelemetry<'_>) -> crate::history::SearchObservation {
    let (query, options, response, cached, timing_ms) =
        (t.query, t.options, t.response, t.cached, t.timing_ms);
    let estimated_credits = if cached {
        0
    } else {
        t.attempts
            .iter()
            .fold(0u64, |acc, a| acc.saturating_add(a.estimated_credits))
    };
    let filters = crate::history::SearchFiltersReceipt {
        site: options.site.clone(),
        exclude_site: options.exclude_site.clone(),
        after: options.after.clone(),
        freshness: options.freshness.map(|f| f.time_range_param().to_string()),
        mode: Some(options.mode.as_str().to_string()),
        limit: options.limit.as_usize(),
        read_results: options.read_results,
    };
    let (provider, providers_used, fallback_from, results) = response.map_or_else(
        || (None, Vec::new(), Vec::new(), Vec::new()),
        |resp| {
            (
                Some(resp.provider.to_string()),
                resp.providers_used
                    .iter()
                    .map(|p| (*p).to_string())
                    .collect(),
                resp.fallback_from
                    .iter()
                    .map(|e| format!("{}:{}", e.provider, e.reason.as_str()))
                    .collect(),
                resp.results
                    .iter()
                    .enumerate()
                    .map(|(i, r)| crate::history::SearchResultReceipt {
                        rank: i + 1,
                        url: r.url.clone(),
                        query_redacted: false,
                        title: r.title.clone(),
                        published_date: r.published_date.clone(),
                        snippet: (!r.snippet.is_empty()).then(|| r.snippet.clone()),
                        extra_snippet_count: r.extra_snippets.len(),
                        alternate_urls: r.alternate_urls.clone(),
                    })
                    .collect(),
            )
        },
    );
    crate::history::SearchObservation {
        query: query.to_string(),
        requested_provider: options.provider.as_str().to_string(),
        provider,
        providers_used,
        filters,
        ok: response.is_some(),
        delivery: if response.is_some() {
            crate::history::DeliveryStatus::Returned
        } else {
            crate::history::DeliveryStatus::Failed
        },
        cached,
        timing_ms,
        estimated_credits,
        attempts: t.attempts,
        fallback_from,
        total_results: results.len(),
        collapsed_duplicates: response.map_or(0, |r| r.collapsed_duplicates),
        results,
        error_kind: response.is_none().then_some(t.error_kind).flatten(),
        explicit_id: None,
    }
}

fn exa_variant_for(provider: ConcreteProvider) -> Option<ExaVariant> {
    (provider == ConcreteProvider::Exa).then(|| match providers::exa_search_type() {
        "auto" => ExaVariant::Auto,
        _ => ExaVariant::Lite,
    })
}

/// Classifies an HTTP status failure from a search provider into a usage-ledger outcome.
fn provider_failure_outcome(status: Option<u16>) -> ProviderCallOutcome {
    match status {
        Some(429) => ProviderCallOutcome::RateLimited,
        Some(402 | 432 | 433) => ProviderCallOutcome::QuotaExhausted,
        _ => ProviderCallOutcome::Failed,
    }
}

/// Classifies a search provider HTTP failure into a bounded, non-PII usage-ledger error tag.
pub(crate) fn provider_error_kind(status: Option<u16>) -> &'static str {
    match status {
        Some(429) => "rate_limited",
        Some(402 | 432 | 433) => "quota_exhausted",
        Some(401) => "http_401",
        Some(403) => "http_403",
        Some(400..=499) => "http_4xx",
        Some(500..=599) => "http_5xx",
        Some(_) => "http_error",
        None => "transport",
    }
}

fn pending_search_failure(
    surface: crate::surface::CallerSurface,
    provider: &str,
    status: Option<u16>,
    timing_ms: u64,
) -> PendingFailure {
    let detail = match status {
        Some(429) => "HTTP 429 rate limited".to_string(),
        Some(code @ (402 | 432 | 433)) => format!("HTTP {code} quota exhausted"),
        Some(code) => format!("HTTP {code} provider error"),
        None => "provider transport error".to_string(),
    };
    let mut pending = PendingFailure::new(
        surface,
        FailureOp::Search,
        provider_error_kind(status),
        timing_ms,
    );
    pending.status = status;
    pending.strategy = Some(provider.to_string());
    pending.raw_target = Some(format!("provider:{provider}"));
    pending.raw_detail = Some(detail);
    pending.detail_is_presanitized = true;
    pending
}

fn build_surcharge_warning(
    attempts: &[crate::history::SearchAttemptRecord],
    requested_limit: usize,
    options: &SearchOptions,
) -> Option<String> {
    if requested_limit <= 10 {
        return None;
    }
    let notes: Vec<String> = attempts
        .iter()
        .filter_map(|attempt| {
            let provider = ConcreteProvider::ALL
                .iter()
                .copied()
                .find(|p| p.as_str() == attempt.provider)?;
            budget::surcharge_note(
                provider,
                requested_limit,
                attempt.estimated_credits,
                options,
            )
        })
        .collect();
    (!notes.is_empty()).then(|| notes.join("; "))
}

fn bounded_snippet(text: &str) -> String {
    const LIMIT: usize = 1400;
    let (mut snippet, mut space, mut count) = (String::new(), false, 0);
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !snippet.is_empty();
            continue;
        }
        if count + usize::from(space) >= LIMIT {
            if count == LIMIT {
                snippet.pop();
            }
            snippet.truncate(snippet.trim_end().len());
            snippet.push('…');
            break;
        }
        if space {
            snippet.push(' ');
            count += 1;
            space = false;
        }
        snippet.push(ch);
        count += 1;
    }
    snippet
}

#[derive(Debug, Clone)]
struct Abandonment {
    message: String,
    estimated_credits: u64,
}

#[derive(Debug, Clone)]
enum AttemptResult {
    Success(ProviderSuccess),
    Failure(ProviderFailure),
    Abandoned(Abandonment),
}

#[derive(Debug, Clone)]
struct CompletedAttempt {
    reservation: ProviderReservation,
    dispatched_at: Option<tokio::time::Instant>,
    completed_at: tokio::time::Instant,
    sub_limit: usize,
    cost: u64,
    result: AttemptResult,
}

impl CompletedAttempt {
    fn from_execution(
        reservation: ProviderReservation,
        dispatched_at: tokio::time::Instant,
        completed_at: tokio::time::Instant,
        sub_limit: usize,
        cost: u64,
        outcome: Result<ProviderSuccess, ProviderFailure>,
    ) -> Self {
        let result = match outcome {
            Ok(success) => AttemptResult::Success(success),
            Err(failure) => AttemptResult::Failure(failure),
        };
        Self {
            reservation,
            dispatched_at: Some(dispatched_at),
            completed_at,
            sub_limit,
            cost,
            result,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.dispatched_at.map_or(0, |start| {
            self.completed_at
                .saturating_duration_since(start)
                .as_millis() as u64
        })
    }

    /// Single conversion from one completed execution fact into durable state, telemetry,
    /// failure-log, fallback, and fusion representations.
    fn into_effects(self) -> ConvertedAttempt {
        let timing_ms = self.elapsed_ms();
        let slot = self.reservation.slot;
        let provider = self.reservation.provider;
        let wait_ms = self.reservation.wait_ms;
        let sub_limit = self.sub_limit;
        match self.result {
            AttemptResult::Success(mut success) => {
                sanitize_search_results(&mut success.results);
                let reported_cost_micro_usd = success.reported_cost_micro_usd;
                ConvertedAttempt {
                    dispatch_outcome: Some(DispatchOutcome::Success),
                    telemetry: Some(AttemptTelemetry {
                        provider,
                        outcome: ProviderCallOutcome::Succeeded,
                        history_outcome: "succeeded",
                        status_code: Some(200),
                        error_kind: None,
                        credits: self.cost,
                        exa_variant: exa_variant_for(provider),
                        reported_cost_micro_usd,
                        sub_limit,
                        paced_ms: wait_ms,
                        timing_ms,
                    }),
                    failure_log: None,
                    fallback: None,
                    success: Some((slot, provider, success)),
                }
            }
            AttemptResult::Failure(failure) if failure.blocked => ConvertedAttempt {
                dispatch_outcome: None,
                telemetry: None,
                failure_log: None,
                fallback: Some(ProviderAttempt::BudgetSkipped {
                    provider,
                    reason: failure.message,
                }),
                success: None,
            },
            AttemptResult::Failure(failure) => {
                let err_kind = provider_error_kind(failure.status);
                let status = failure.status;
                ConvertedAttempt {
                    dispatch_outcome: Some(DispatchOutcome::Failure {
                        status,
                        cooldown_secs: failure.cooldown_secs,
                    }),
                    telemetry: Some(AttemptTelemetry {
                        provider,
                        outcome: provider_failure_outcome(status),
                        history_outcome: err_kind,
                        status_code: status,
                        error_kind: Some(err_kind.to_string()),
                        credits: 0,
                        exa_variant: None,
                        reported_cost_micro_usd: None,
                        sub_limit,
                        paced_ms: wait_ms,
                        timing_ms,
                    }),
                    failure_log: Some((status, timing_ms)),
                    fallback: Some(ProviderAttempt::Failed {
                        provider,
                        status,
                        message: failure.message,
                        timed_out: failure.timed_out,
                    }),
                    success: None,
                }
            }
            AttemptResult::Abandoned(abandonment) => {
                let was_dispatched = self.dispatched_at.is_some();
                let telemetry = was_dispatched.then_some(AttemptTelemetry {
                    provider,
                    outcome: ProviderCallOutcome::Abandoned,
                    history_outcome: "abandoned",
                    status_code: None,
                    error_kind: None,
                    credits: abandonment.estimated_credits,
                    exa_variant: None,
                    reported_cost_micro_usd: None,
                    sub_limit,
                    paced_ms: 0,
                    timing_ms: 0,
                });
                ConvertedAttempt {
                    dispatch_outcome: None,
                    telemetry,
                    failure_log: None,
                    fallback: Some(ProviderAttempt::Failed {
                        provider,
                        status: None,
                        message: abandonment.message,
                        timed_out: true,
                    }),
                    success: None,
                }
            }
        }
    }
}

struct ConvertedAttempt {
    dispatch_outcome: Option<DispatchOutcome>,
    telemetry: Option<AttemptTelemetry>,
    failure_log: Option<(Option<u16>, u64)>,
    fallback: Option<ProviderAttempt>,
    success: Option<(usize, ConcreteProvider, ProviderSuccess)>,
}

struct ScheduledDispatch {
    reservation: ProviderReservation,
    sub_limit: usize,
    cost: u64,
    dispatched: Arc<AtomicBool>,
}

fn abandoned_attempt(
    dispatch: ScheduledDispatch,
    dispatched_at: Option<tokio::time::Instant>,
    completed_at: tokio::time::Instant,
    grace: Duration,
) -> CompletedAttempt {
    let was_dispatched = dispatched_at.is_some();
    let message = if was_dispatched {
        format!(
            "dropped: no answer within {}ms of the first provider",
            grace.as_millis()
        )
    } else {
        format!(
            "dropped before dispatch: pacing wait exceeded {}ms grace window",
            grace.as_millis()
        )
    };
    CompletedAttempt {
        reservation: dispatch.reservation,
        dispatched_at,
        completed_at,
        sub_limit: dispatch.sub_limit,
        cost: dispatch.cost,
        result: AttemptResult::Abandoned(Abandonment {
            message,
            estimated_credits: if was_dispatched { dispatch.cost } else { 0 },
        }),
    }
}

#[derive(Clone)]
struct SettlementSink {
    state_dir: PathBuf,
    surface: crate::surface::CallerSurface,
    background_work: crate::runtime::BackgroundWork,
}

impl SettlementSink {
    fn from_context(ctx: &RuntimeContext) -> Self {
        Self {
            state_dir: ctx.config.state_dir.clone(),
            surface: ctx.config.caller_surface,
            background_work: ctx.background_work.clone(),
        }
    }

    fn spawn_persist(&self, items: Vec<PendingPersist>) {
        if items.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let sink = self.clone();
        let guard = sink.background_work.track();
        let now_secs = now_epoch_secs();
        handle.spawn_blocking(move || {
            let _guard = guard;
            for item in items {
                let _ = persist_settlement_sync(&sink.state_dir, sink.surface, now_secs, item);
            }
        });
    }
}

struct CollectGuard {
    sink: Option<SettlementSink>,
    grace: Duration,
    grace_deadline: Option<tokio::time::Instant>,
    join_set: Option<JoinSet<CompletedAttempt>>,
    pending: BTreeMap<usize, ScheduledDispatch>,
    collected: Vec<CompletedAttempt>,
}

impl CollectGuard {
    fn record_attempt(&mut self, attempt: CompletedAttempt) {
        if self.pending.remove(&attempt.reservation.slot).is_none() {
            return;
        }
        if matches!(attempt.result, AttemptResult::Success(_)) {
            let candidate = attempt.completed_at + self.grace;
            self.grace_deadline = Some(self.grace_deadline.map_or(candidate, |d| d.min(candidate)));
        }
        self.collected.push(attempt);
    }

    fn finalize_collected(
        collected: Vec<CompletedAttempt>,
        grace_deadline: Option<tokio::time::Instant>,
        grace: Duration,
    ) -> Vec<CompletedAttempt> {
        let mut finalized = Vec::with_capacity(collected.len());
        for attempt in collected {
            if grace_deadline.is_some_and(|deadline| attempt.completed_at >= deadline) {
                let dispatched_at = attempt.dispatched_at;
                let completed_at = attempt.completed_at;
                finalized.push(abandoned_attempt(
                    ScheduledDispatch {
                        reservation: attempt.reservation,
                        sub_limit: attempt.sub_limit,
                        cost: attempt.cost,
                        dispatched: Arc::new(AtomicBool::new(dispatched_at.is_some())),
                    },
                    dispatched_at,
                    completed_at,
                    grace,
                ));
            } else {
                finalized.push(attempt);
            }
        }
        finalized
    }

    fn finish(mut self) -> Vec<CompletedAttempt> {
        self.sink = None;
        drop(self.join_set.take());
        let mut finalized = Self::finalize_collected(
            std::mem::take(&mut self.collected),
            self.grace_deadline,
            self.grace,
        );
        let abandoned_at = self
            .grace_deadline
            .unwrap_or_else(tokio::time::Instant::now);
        for (_, dispatch) in std::mem::take(&mut self.pending) {
            let dispatched_at = dispatch
                .dispatched
                .load(Ordering::Acquire)
                .then_some(abandoned_at);
            finalized.push(abandoned_attempt(
                dispatch,
                dispatched_at,
                abandoned_at,
                self.grace,
            ));
        }
        finalized.sort_by_key(|a| a.reservation.slot);
        finalized
    }
}

impl Drop for CollectGuard {
    fn drop(&mut self) {
        let Some(sink) = self.sink.take() else {
            return;
        };
        if let Some(mut js) = self.join_set.take() {
            while let Some(joined) = js.try_join_next() {
                if let Ok(attempt) = joined {
                    self.record_attempt(attempt);
                }
            }
            // Dropping `js` aborts all still-pending provider tasks.
        }
        let mut completed = Self::finalize_collected(
            std::mem::take(&mut self.collected),
            self.grace_deadline,
            self.grace,
        );
        completed.sort_by_key(|a| a.reservation.slot);
        let items = completed
            .into_iter()
            .map(CompletedAttempt::into_pending_persist)
            .collect();
        sink.spawn_persist(items);
    }
}

struct PendingSettlementGuard {
    sink: Option<SettlementSink>,
    remaining: VecDeque<CompletedAttempt>,
}

impl PendingSettlementGuard {
    fn new(sink: SettlementSink, attempts: Vec<CompletedAttempt>) -> Self {
        Self {
            sink: Some(sink),
            remaining: attempts.into(),
        }
    }

    fn pop_front(&mut self) -> Option<CompletedAttempt> {
        self.remaining.pop_front()
    }
}

impl Drop for PendingSettlementGuard {
    fn drop(&mut self) {
        let Some(sink) = self.sink.take() else {
            return;
        };
        let items = self
            .remaining
            .drain(..)
            .map(CompletedAttempt::into_pending_persist)
            .collect();
        sink.spawn_persist(items);
    }
}

/// Runs federated provider futures and collects completion facts without performing any durable
/// settlement inside the grace-window loop. Returned attempts are sorted by reservation slot.
/// On cancellation, any already-completed attempts are handed off to bounded background
/// settlement while still-pending provider tasks are aborted.
async fn collect_federated_attempts<F, Fut>(
    dispatches: Vec<ScheduledDispatch>,
    grace: Duration,
    settlement_sink: Option<SettlementSink>,
    mut run_provider: F,
) -> Vec<CompletedAttempt>
where
    F: FnMut(ProviderReservation, Arc<AtomicBool>) -> Fut,
    Fut: std::future::Future<
            Output = (
                Option<tokio::time::Instant>,
                tokio::time::Instant,
                Result<ProviderSuccess, ProviderFailure>,
            ),
        > + Send
        + 'static,
{
    let mut join_set: JoinSet<CompletedAttempt> = JoinSet::new();
    let mut pending: BTreeMap<usize, ScheduledDispatch> = BTreeMap::new();

    for dispatch in dispatches {
        let slot = dispatch.reservation.slot;
        let sub_limit = dispatch.sub_limit;
        let cost = dispatch.cost;
        let reservation = dispatch.reservation.clone();
        let dispatched = Arc::clone(&dispatch.dispatched);
        pending.insert(slot, dispatch);
        let fut = run_provider(reservation.clone(), dispatched);
        join_set.spawn(crate::work::inherit(async move {
            let (dispatched_at, completed_at, res) = fut.await;
            let result = match res {
                Ok(success) => AttemptResult::Success(success),
                Err(failure) => AttemptResult::Failure(failure),
            };
            CompletedAttempt {
                reservation,
                dispatched_at,
                completed_at,
                sub_limit,
                cost,
                result,
            }
        }));
    }

    let capacity = pending.len();
    let mut guard = CollectGuard {
        sink: settlement_sink,
        grace,
        grace_deadline: None,
        join_set: Some(join_set),
        pending,
        collected: Vec::with_capacity(capacity),
    };

    // Once the first provider succeeds, the rest get `grace` from that provider's recorded
    // completion instant to join the fusion; zero disk I/O or lock waits run in this loop.
    loop {
        let next = match guard.grace_deadline {
            Some(deadline) => {
                let Some(js) = guard.join_set.as_mut() else {
                    break;
                };
                match tokio::time::timeout_at(deadline, js.join_next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        js.abort_all();
                        break;
                    }
                }
            }
            None => {
                let Some(js) = guard.join_set.as_mut() else {
                    break;
                };
                js.join_next().await
            }
        };
        let Some(joined) = next else {
            break;
        };
        let attempt = match joined {
            Ok(item) => item,
            Err(err) => {
                crate::log::warn!("federated search task panicked/cancelled: {err}");
                continue;
            }
        };
        guard.record_attempt(attempt);
    }

    guard.finish()
}

async fn run_state_task<T: Send + 'static>(
    ctx: &RuntimeContext,
    f: impl FnOnce(&Path) -> Result<T> + Send + 'static,
) -> Result<T> {
    let dir = ctx.config.state_dir.clone();
    ctx.spawn_blocking_tracked(move || f(&dir))
        .await
        .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))?
}

struct AttemptTelemetry {
    provider: ConcreteProvider,
    outcome: ProviderCallOutcome,
    history_outcome: &'static str,
    status_code: Option<u16>,
    error_kind: Option<String>,
    credits: u64,
    exa_variant: Option<ExaVariant>,
    reported_cost_micro_usd: Option<u64>,
    sub_limit: usize,
    paced_ms: u64,
    timing_ms: u64,
}

struct PendingPersist {
    provider: ConcreteProvider,
    fingerprint: Option<String>,
    reservation_seq: u64,
    generation: u64,
    is_success: bool,
    dispatch_outcome: Option<DispatchOutcome>,
    telemetry: Option<AttemptTelemetry>,
    failure_log: Option<(Option<u16>, u64)>,
}

impl CompletedAttempt {
    fn into_pending_persist(self) -> PendingPersist {
        let reservation = self.reservation.clone();
        let is_success = matches!(self.result, AttemptResult::Success(_));
        let converted = self.into_effects();
        PendingPersist {
            provider: reservation.provider,
            fingerprint: reservation.fingerprint,
            reservation_seq: reservation.reservation_seq,
            generation: reservation.generation,
            is_success,
            dispatch_outcome: converted.dispatch_outcome,
            telemetry: converted.telemetry,
            failure_log: converted.failure_log,
        }
    }
}

impl AttemptTelemetry {
    fn into_parts(self) -> (StatsEvent, crate::history::SearchAttemptRecord) {
        let provider_name = self.provider.as_str().to_string();
        let event = StatsEvent::SearchProvider {
            provider: provider_name.clone(),
            outcome: self.outcome,
            error_kind: self.error_kind,
            credits: self.credits,
            exa_variant: self.exa_variant,
            reported_cost_micro_usd: self.reported_cost_micro_usd,
            paced_ms: self.paced_ms,
            timing_ms: self.timing_ms,
        };
        let record = crate::history::SearchAttemptRecord {
            provider: provider_name,
            outcome: self.history_outcome.to_string(),
            status_code: self.status_code,
            estimated_credits: self.credits,
            exa_variant: exa_variant_label(self.provider),
            sub_limit: Some(self.sub_limit),
            timing_ms: self.timing_ms,
            paced_ms: self.paced_ms,
        };
        (event, record)
    }
}

fn persist_settlement_sync(
    state_dir: &Path,
    surface: crate::surface::CallerSurface,
    now_secs: u64,
    item: PendingPersist,
) -> Result<()> {
    let persist_err = if let Some(dispatch_outcome) = item.dispatch_outcome {
        let target = OutcomeTarget {
            provider: item.provider,
            fingerprint: item.fingerprint.as_deref(),
            reservation_seq: Some(item.reservation_seq),
            generation: Some(item.generation),
        };
        record_outcome_with_seq_sync(state_dir, &target, dispatch_outcome, now_secs).err()
    } else {
        None
    };
    if item.is_success {
        if let Some(err) = persist_err {
            return Err(err);
        }
    }
    if let Some(t) = item.telemetry {
        let (event, _) = t.into_parts();
        crate::usage::record_event_at(state_dir, event, now_secs);
    }
    if let Some((status_code, timing_ms)) = item.failure_log {
        pending_search_failure(surface, item.provider.as_str(), status_code, timing_ms)
            .record(state_dir);
    }
    Ok(())
}

fn exa_variant_label(provider: ConcreteProvider) -> Option<String> {
    exa_variant_for(provider).map(|v| match v {
        ExaVariant::Lite => "lite".to_string(),
        ExaVariant::Auto => "auto".to_string(),
    })
}

fn budget_skip_attempts(skips: Vec<budget::BudgetSkip>) -> Vec<ProviderAttempt> {
    skips
        .into_iter()
        .map(|s| ProviderAttempt::BudgetSkipped {
            provider: s.provider,
            reason: s.reason,
        })
        .collect()
}

fn collect_fallbacks(
    attempts: &[ProviderAttempt],
    exclude: impl Fn(&str) -> bool,
) -> Vec<FallbackEntry> {
    let mut fallback_from: Vec<FallbackEntry> = Vec::new();
    for attempt in attempts {
        let name = attempt.provider().as_str();
        if !exclude(name) && !fallback_from.iter().any(|entry| entry.provider == name) {
            fallback_from.push(FallbackEntry::new(name, attempt.fallback_reason()));
        }
    }
    fallback_from
}

async fn settle_completed_attempt(
    ctx: &RuntimeContext,
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
    fallback_attempts: Option<&mut Vec<ProviderAttempt>>,
    completed: CompletedAttempt,
    warn_ctx: Option<&str>,
) -> Result<Result<ProviderSuccess, String>> {
    let reservation = completed.reservation.clone();
    let is_success = matches!(completed.result, AttemptResult::Success(_));
    let converted = completed.into_effects();
    let provider = reservation.provider;

    if let (Some(prefix), Some(ProviderAttempt::Failed { message, .. })) =
        (warn_ctx, converted.fallback.as_ref())
    {
        if converted.dispatch_outcome.is_some() {
            crate::log::warn!("{prefix} {} failed: {message}", provider.as_str());
        }
    }

    let attempt_record = converted.telemetry.as_ref().map(|t| {
        let provider_name = t.provider.as_str().to_string();
        crate::history::SearchAttemptRecord {
            provider: provider_name,
            outcome: t.history_outcome.to_string(),
            status_code: t.status_code,
            estimated_credits: t.credits,
            exa_variant: exa_variant_label(t.provider),
            sub_limit: Some(t.sub_limit),
            timing_ms: t.timing_ms,
            paced_ms: t.paced_ms,
        }
    });
    let item = PendingPersist {
        provider,
        fingerprint: reservation.fingerprint,
        reservation_seq: reservation.reservation_seq,
        generation: reservation.generation,
        is_success,
        dispatch_outcome: converted.dispatch_outcome,
        telemetry: converted.telemetry,
        failure_log: converted.failure_log,
    };
    let state_dir = ctx.config.state_dir.clone();
    let surface = ctx.config.caller_surface;
    let now_secs = now_epoch_secs();
    // Spawn durable state, usage, and failure persistence in one tracked blocking unit so
    // cancellation mid-await still completes the entire attempt's accounting.
    let persisted = ctx
        .spawn_blocking_tracked(move || {
            persist_settlement_sync(&state_dir, surface, now_secs, item)
        })
        .await
        .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))?;

    if is_success {
        persisted?;
    }
    if let Some(record) = attempt_record {
        attempt_log.push(record);
    }

    let msg = converted.fallback.as_ref().map(|a| match a {
        ProviderAttempt::Failed { message, .. } => message.clone(),
        ProviderAttempt::BudgetSkipped { reason, .. } => reason.clone(),
        _ => String::new(),
    });
    if let (Some(list), Some(attempt)) = (fallback_attempts, converted.fallback) {
        list.push(attempt);
    }
    match converted.success {
        Some((_, _, success)) => Ok(Ok(success)),
        None => Ok(Err(msg.unwrap_or_default())),
    }
}

async fn search_explicit(
    call: &SearchCall<'_>,
    provider: ConcreteProvider,
    cred_pair: (Option<&ResolvedCredential>, Option<String>),
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
) -> Result<SearchResponse> {
    let (cred_opt, fp_opt) = cred_pair;
    let fp_c = fp_opt.clone();
    let (reservation_seq, generation) = run_state_task(call.runtime, move |dir| {
        reserve_explicit_sync(dir, provider, fp_c.as_deref(), now_epoch_ms())
    })
    .await?;
    let reservation = ProviderReservation {
        slot: 0,
        provider,
        fingerprint: fp_opt,
        wait_ms: 0,
        reservation_seq,
        generation,
    };
    let dispatched_at = tokio::time::Instant::now();
    let outcome = execute_concrete_provider(
        call,
        provider,
        cred_opt.map(|c| c.value.as_str()),
        call.count,
    )
    .await;
    let completed = CompletedAttempt::from_execution(
        reservation,
        dispatched_at,
        tokio::time::Instant::now(),
        call.count,
        budget::estimated_cost(provider, call.count, call.options),
        outcome,
    );
    match settle_completed_attempt(call.runtime, attempt_log, None, completed, None).await? {
        Ok(s) => Ok(SearchResponse::from_dispatch(
            provider.as_str(),
            Vec::new(),
            s.results,
            0,
            s.site_drops,
            Vec::new(),
        )),
        Err(msg) => bail!("{msg}"),
    }
}

async fn search_auto(
    call: &SearchCall<'_>,
    auth: &ProviderAuth<'_>,
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
) -> Result<SearchResponse> {
    let ctx = call.runtime;
    let intent_order: Vec<ConcreteProvider> = auto_candidate_order(call.query, call.options)
        .into_iter()
        .filter(|&p| p == ConcreteProvider::DuckDuckGo || auth.creds.contains_key(&p))
        .collect();
    let BudgetPlan {
        ranked: configured_order,
        skipped: budget_skips,
        conserve,
    } = evaluate_budget_plan(
        ctx,
        &intent_order,
        auth.fingerprints,
        call.count,
        call.options,
    )
    .await?;
    if configured_order
        .iter()
        .any(|p| *p != ConcreteProvider::DuckDuckGo)
        && (!ctx.config.use_daemon || ctx.config.proxy.is_active())
    {
        let _ = ctx.http_client();
    }

    let timeout_ms = ctx.config.timeout.as_millis().min(u64::MAX as u128) as u64;
    // The fetch-sized `--timeout` bounds the whole chain; each hop gets at most
    // SEARCH_HOP_TIMEOUT, so one hung provider cannot use up every later candidate's time.
    let deadline = Instant::now() + ctx.config.timeout;
    let mut tried = Vec::new();
    let mut attempts = budget_skip_attempts(budget_skips);
    let mut skipped_recorded: HashSet<ConcreteProvider> = HashSet::new();
    let mut total_paced_ms = 0u64;
    let mut answered_empty: Option<ConcreteProvider> = None;

    loop {
        let remaining: Vec<ConcreteProvider> = configured_order
            .iter()
            .copied()
            .filter(|p| !tried.contains(p))
            .collect();
        if remaining.is_empty() {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(250) {
            for provider in remaining {
                attempts.push(ProviderAttempt::Failed {
                    provider,
                    status: None,
                    message: format!(
                        "not tried: the {}s search timeout was used up",
                        ctx.config.timeout.as_secs()
                    ),
                    timed_out: true,
                });
            }
            break;
        }

        let conserve_c = conserve.clone();
        let fps_c = auth.fingerprints.clone();
        let decision = run_state_task(ctx, move |dir| {
            reserve_dispatch_with_seq_sync(
                dir,
                &remaining,
                &conserve_c,
                &fps_c,
                now_epoch_ms(),
                timeout_ms,
            )
        })
        .await?;

        let (provider, wait_ms, reservation_seq, generation, skipped) = match decision {
            DispatchDecision::Selected {
                provider,
                wait_ms,
                reservation_seq,
                generation,
                skipped,
            } => (provider, wait_ms, reservation_seq, generation, skipped),
            DispatchDecision::AllCooledDown { skipped } => {
                record_skipped_attempts(&mut attempts, &mut skipped_recorded, skipped);
                break;
            }
        };

        record_skipped_attempts(&mut attempts, &mut skipped_recorded, skipped);

        if wait_ms > 0 {
            total_paced_ms = total_paced_ms.saturating_add(wait_ms);
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }

        let secret = auth.creds.get(&provider).map(|c| c.value.as_str());
        let cost = budget::estimated_cost(provider, call.count, call.options);
        let hop =
            provider_hop_timeout(provider).min(deadline.saturating_duration_since(Instant::now()));
        let reservation = ProviderReservation {
            slot: 0,
            provider,
            fingerprint: auth.fingerprints.get(&provider).cloned(),
            wait_ms,
            reservation_seq,
            generation,
        };
        let dispatched_at = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(
            hop,
            execute_concrete_provider(call, provider, secret, call.count),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ProviderFailure {
                blocked: false,
                status: None,
                cooldown_secs: 60,
                message: format!("no answer within {}ms", hop.as_millis()),
                timed_out: true,
            })
        });
        let completed = CompletedAttempt::from_execution(
            reservation,
            dispatched_at,
            tokio::time::Instant::now(),
            call.count,
            cost,
            outcome,
        );
        if let Ok(s) = settle_completed_attempt(
            ctx,
            attempt_log,
            Some(&mut attempts),
            completed,
            Some("search provider"),
        )
        .await?
        {
            // Applying a site filter earlier must not cause a new metered
            // fallback when the free provider did return candidates.
            if s.results.is_empty() && s.site_drops == 0 && continues_past_empty(provider) {
                // A self-hosted or scraped index can answer 200 with nothing when its
                // upstream engines are blocked; a keyed provider may still find results.
                attempts.push(ProviderAttempt::Empty { provider });
                answered_empty.get_or_insert(provider);
                tried.push(provider);
                continue;
            }
            return Ok(auto_response(
                provider,
                s.results,
                total_paced_ms,
                s.site_drops,
                &attempts,
            ));
        }
        if call.check.cached().is_some() {
            break;
        }
        tried.push(provider);
    }

    if let Some(provider) = answered_empty {
        return Ok(auto_response(
            provider,
            Vec::new(),
            total_paced_ms,
            0,
            &attempts,
        ));
    }
    bail!("{}", format_all_attempts_failed(&attempts))
}

/// Free providers whose empty answer sends `auto` on to the next candidate. A metered
/// provider's empty answer stands: retrying elsewhere would spend credits on a query that
/// plausibly has no results.
fn continues_past_empty(provider: ConcreteProvider) -> bool {
    matches!(
        provider,
        ConcreteProvider::Searxng | ConcreteProvider::DuckDuckGo
    )
}

fn auto_response(
    provider: ConcreteProvider,
    results: Vec<SearchResult>,
    paced_ms: u64,
    site_dropped_results: usize,
    attempts: &[ProviderAttempt],
) -> SearchResponse {
    let fallback_from = collect_fallbacks(attempts, |name| name == provider.as_str());
    SearchResponse::from_dispatch(
        provider.as_str(),
        Vec::new(),
        results,
        paced_ms,
        site_dropped_results,
        fallback_from,
    )
}

async fn search_federated(
    call: &SearchCall<'_>,
    auth: &ProviderAuth<'_>,
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
) -> Result<SearchResponse> {
    let ctx = call.runtime;
    let all_configured: Vec<ConcreteProvider> = auth.creds.keys().copied().collect();
    let timeout_ms = ctx.config.timeout.as_millis().min(u64::MAX as u128) as u64;
    let sub_limit = call.count;
    // `ranked` drops budget-skipped providers; `reserve_federated` applies its own preference
    // order and moves the `conserve` providers behind the rest.
    let BudgetPlan {
        ranked,
        skipped: budget_skips,
        conserve,
    } = evaluate_budget_plan(
        ctx,
        &all_configured,
        auth.fingerprints,
        sub_limit,
        call.options,
    )
    .await?;

    let fps_c = auth.fingerprints.clone();
    let reservation = run_state_task(ctx, move |dir| {
        reserve_federated_sync(dir, &ranked, &conserve, &fps_c, now_epoch_ms(), timeout_ms)
    })
    .await?;

    let mut attempts = budget_skip_attempts(budget_skips);
    attempts.extend(
        reservation
            .skipped
            .into_iter()
            .map(|s| ProviderAttempt::Skipped {
                provider: s.provider,
                cooldown_remaining_secs: s.cooldown_remaining_secs,
                last_error_status: s.last_error_status,
            }),
    );

    if reservation.selected.is_empty() {
        bail!("{}", format_all_attempts_failed(&attempts));
    }

    let max_paced_ms = reservation
        .selected
        .iter()
        .map(|r| r.wait_ms)
        .max()
        .unwrap_or(0);
    let mut successes: Vec<(usize, ConcreteProvider, Vec<SearchResult>)> = Vec::new();
    let mut total_site_drops = 0usize;

    if reservation.selected.len() == 1
        && reservation.selected[0].provider == ConcreteProvider::DuckDuckGo
    {
        let dispatch = reservation
            .selected
            .into_iter()
            .next()
            .expect("single duckduckgo reservation");
        let (slot, provider) = (dispatch.slot, dispatch.provider);
        let dispatched_at = tokio::time::Instant::now();
        let outcome = execute_concrete_provider(call, provider, None, sub_limit).await;
        let completed = CompletedAttempt::from_execution(
            dispatch,
            dispatched_at,
            tokio::time::Instant::now(),
            sub_limit,
            0,
            outcome,
        );
        if let Ok(s) =
            settle_completed_attempt(ctx, attempt_log, Some(&mut attempts), completed, None).await?
        {
            successes.push((slot, provider, s.results));
        }
    } else {
        let transport = SearchHttpTransport::from_context(ctx)?;
        let settlement_sink = SettlementSink::from_context(ctx);
        let dispatches: Vec<ScheduledDispatch> = reservation
            .selected
            .into_iter()
            .map(|r| {
                let cost = budget::estimated_cost(r.provider, sub_limit, call.options);
                ScheduledDispatch {
                    reservation: r,
                    sub_limit,
                    cost,
                    dispatched: Arc::new(AtomicBool::new(false)),
                }
            })
            .collect();
        let commits = Arc::new(credits::Commits::default());
        let completed_attempts = collect_federated_attempts(
            dispatches,
            FEDERATED_GRACE,
            Some(settlement_sink.clone()),
            |r, dispatched| {
                let transport = transport.clone();
                let provider = r.provider;
                let wait_ms = r.wait_ms;
                let timeout = ctx.config.timeout.min(provider_hop_timeout(provider));
                let secret = auth
                    .creds
                    .get(&provider)
                    .map(|c| c.value.as_str().to_string())
                    .unwrap_or_default();
                let raw_query = call.query.to_string();
                let options = call.options.clone();
                let endpoints = call.endpoints.clone();
                let state_dir = ctx.config.state_dir.clone();
                let policy = call.policy_override;
                let check = Arc::clone(&call.check);
                let commits = Arc::clone(&commits);
                let work = ctx.background_work.clone();
                async move {
                    if wait_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    let dispatched_at = tokio::time::Instant::now();
                    let res = execute_json_provider(&JsonProviderRequest {
                        admission: providers::Admission {
                            check: &check,
                            dir: &state_dir,
                            work: &work,
                            commits: Some(&commits),
                            policy,
                            dispatched: Some(&dispatched),
                        },
                        transport: &transport,
                        timeout,
                        provider,
                        secret: &secret,
                        raw_query: &raw_query,
                        limit: sub_limit,
                        options: &options,
                        endpoints: &endpoints,
                    })
                    .await;
                    let completed_at = tokio::time::Instant::now();
                    (
                        dispatched.load(Ordering::Acquire).then_some(dispatched_at),
                        completed_at,
                        res,
                    )
                }
            },
        )
        .await;

        // Phase 2: settle every completed and abandoned attempt deterministically in slot order
        // before returning, preserving bounded blocking work and drop-safe handoff for any
        // remaining slots if the caller future is cancelled mid-settlement.
        let mut remaining = PendingSettlementGuard::new(settlement_sink, completed_attempts);
        let mut settlement_err = commits.finish().await.err();
        while let Some(completed) = remaining.pop_front() {
            let (slot, provider) = (completed.reservation.slot, completed.reservation.provider);
            match settle_completed_attempt(
                ctx,
                attempt_log,
                Some(&mut attempts),
                completed,
                Some("federated search provider"),
            )
            .await
            {
                Ok(Ok(s)) => {
                    total_site_drops = total_site_drops.saturating_add(s.site_drops);
                    successes.push((slot, provider, s.results));
                }
                Ok(Err(_)) => {}
                Err(err) => {
                    settlement_err.get_or_insert(err);
                }
            }
        }
        if let Some(err) = settlement_err {
            return Err(err);
        }
    }

    if successes.is_empty() {
        bail!("{}", format_all_attempts_failed(&attempts));
    }

    debug_assert!(successes.windows(2).all(|w| w[0].0 < w[1].0));
    let providers_used: Vec<&'static str> = successes.iter().map(|(_, p, _)| p.as_str()).collect();
    let results = fuse_rrf(
        successes,
        call.options.extra_snippets,
        call.options.read_results,
        |provider| fusion_weight(provider, call.query, call.options.mode),
    );
    // Providers skipped for budget or cooldown, failed, or dropped, so none is a silent
    // omission (docs/34).
    let fallback_from = collect_fallbacks(&attempts, |name| providers_used.contains(&name));
    Ok(SearchResponse::from_dispatch(
        "federated",
        providers_used,
        results,
        max_paced_ms,
        total_site_drops,
        fallback_from,
    ))
}

struct FusedEntry {
    canonical_url: String,
    score: f64,
    provider_hit_count: usize,
    min_rank: usize,
    first_provider_slot: usize,
    title: String,
    url: String,
    snippet: String,
    published_date: Option<String>,
    extra_snippets: Vec<String>,
}

fn merge_snippets(
    primary: &mut String,
    extras: &mut Vec<String>,
    incoming: String,
    incoming_extras: Vec<String>,
    include_extra: bool,
    on_replace: impl FnOnce(&str),
) {
    if !incoming.is_empty() {
        if incoming.len() > primary.len() {
            on_replace(&incoming);
            let displaced = std::mem::replace(primary, incoming);
            if include_extra && !displaced.is_empty() {
                push_unique_extra(extras, primary, displaced);
            }
        } else if include_extra {
            push_unique_extra(extras, primary, incoming);
        }
    }
    if include_extra {
        for extra in incoming_extras {
            push_unique_extra(extras, primary, extra);
        }
    }
}

/// How much one provider's ranking counts in federated fusion for this query: the provider
/// built for the query's kind leads (Exa for semantic queries, Serper for exact ones).
fn fusion_weight(provider: ConcreteProvider, raw_query: &str, mode: SearchMode) -> f64 {
    let lexical = match mode {
        SearchMode::Semantic => false,
        SearchMode::Exact => true,
        SearchMode::Auto => is_lexical_needle(raw_query),
    };
    match (mode, lexical, provider) {
        (SearchMode::Semantic, _, ConcreteProvider::Exa) => 1.5,
        (SearchMode::Semantic, _, ConcreteProvider::Parallel | ConcreteProvider::Tavily) => 1.2,
        (_, true, ConcreteProvider::Serper) => 1.2,
        _ => 1.0,
    }
}

fn canonical_url_and_host(raw: &str) -> (String, String) {
    match url::Url::parse(raw) {
        Ok(parsed) => {
            let host = parsed
                .host_str()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            (search_url_key(parsed), host)
        }
        Err(_) => (raw.to_string(), String::new()),
    }
}

pub(super) const MAX_ANCHORS_PER_PAGE: usize = 3;

/// Extracts `(fragment_free_destination, optional_normalized_valid_anchor)` for search-read
/// deduplication. Rejects invalid/secret/landmark fragments so only genuine distinct anchors
/// survive alongside the page destination.
pub(super) fn read_anchor_key(raw_url: &str) -> (String, Option<String>) {
    let base = crate::policy::read_destination(raw_url).to_owned();
    let anchor =
        url::Url::parse(raw_url).ok().and_then(|u| {
            match crate::extract::parse_url_fragment(u.fragment()) {
                crate::extract::FragmentParse::Valid(target) => Some(target.normalized_key()),
                _ => None,
            }
        });
    (base, anchor)
}

/// Deduplicates read-mode search hits while preserving up to `MAX_ANCHORS_PER_PAGE` distinct
/// validated `#anchor` targets per fragment-free page and never allowing secondary anchors
/// from one page to crowd out distinct primary pages within `count`.
pub(super) fn retain_read_results_with_anchor_budget(
    results: &mut Vec<SearchResult>,
    count: usize,
) -> usize {
    let mut seen_by_base: HashMap<String, Vec<Option<String>>> = HashMap::new();
    let mut primary_indices: Vec<(usize, String)> = Vec::new();
    let mut secondary_indices: Vec<(usize, String)> = Vec::new();
    let mut duplicates = 0usize;

    for (idx, item) in results.iter().enumerate() {
        let (base, anchor) = read_anchor_key(&item.url);
        match seen_by_base.get_mut(&base) {
            None => {
                seen_by_base.insert(base.clone(), vec![anchor]);
                primary_indices.push((idx, base));
            }
            Some(anchors) => {
                if anchor.is_some()
                    && anchors.len() < MAX_ANCHORS_PER_PAGE
                    && !anchors.contains(&anchor)
                {
                    anchors.push(anchor);
                    secondary_indices.push((idx, base));
                } else {
                    duplicates += 1;
                }
            }
        }
    }

    let kept_primary = primary_indices.len().min(count);
    let mut keep_idx: Vec<usize> = Vec::with_capacity(count.min(results.len()));
    let mut kept_bases: HashSet<String> = HashSet::with_capacity(kept_primary);
    for (idx, base) in primary_indices.into_iter().take(kept_primary) {
        keep_idx.push(idx);
        kept_bases.insert(base);
    }
    let remaining = count.saturating_sub(keep_idx.len());
    if remaining > 0 {
        for (idx, base) in secondary_indices {
            if kept_bases.contains(&base) {
                keep_idx.push(idx);
                if keep_idx.len() >= count {
                    break;
                }
            }
        }
    }
    keep_idx.sort_unstable();
    let taken = std::mem::take(results);
    let mut iter = taken.into_iter().enumerate();
    for want in keep_idx {
        for (i, item) in iter.by_ref() {
            if i == want {
                results.push(item);
                break;
            }
        }
    }
    duplicates
}

fn fuse_rrf(
    provider_results: Vec<(usize, ConcreteProvider, Vec<SearchResult>)>,
    include_extra_snippets: bool,
    preserve_read_destinations: bool,
    weight: impl Fn(ConcreteProvider) -> f64,
) -> Vec<SearchResult> {
    let weighted = provider_results
        .into_iter()
        .map(|(slot, provider, results)| (slot, weight(provider), results))
        .collect();
    fuse_rrf_weighted(weighted, include_extra_snippets, preserve_read_destinations)
}

fn fuse_rrf_with_docs_index(
    web_results: Vec<SearchResult>,
    docs_results: Vec<SearchResult>,
    include_extra_snippets: bool,
    preserve_read_destinations: bool,
) -> Vec<SearchResult> {
    fuse_rrf_weighted(
        vec![(0, 1.0, docs_results), (1, 1.0, web_results)],
        include_extra_snippets,
        preserve_read_destinations,
    )
}

fn fuse_rrf_weighted(
    provider_results: Vec<(usize, f64, Vec<SearchResult>)>,
    include_extra_snippets: bool,
    preserve_read_destinations: bool,
) -> Vec<SearchResult> {
    let mut fused: HashMap<String, FusedEntry> = HashMap::new();

    for (slot, provider_weight, results) in provider_results {
        let mut seen_in_provider: HashSet<String> = HashSet::new();
        let mut anchors_per_base_in_provider: HashMap<String, usize> = HashMap::new();
        for item in results {
            let canonical = if preserve_read_destinations {
                let (base, anchor) = read_anchor_key(&item.url);
                match anchor {
                    Some(ref frag) => {
                        let key = format!("{base}#{frag}");
                        if seen_in_provider.contains(&key) {
                            continue;
                        }
                        let base_count = anchors_per_base_in_provider.entry(base).or_insert(0);
                        if *base_count >= MAX_ANCHORS_PER_PAGE {
                            continue;
                        }
                        *base_count += 1;
                        key
                    }
                    None => {
                        if seen_in_provider.contains(&base) {
                            continue;
                        }
                        let base_count = anchors_per_base_in_provider
                            .entry(base.clone())
                            .or_insert(0);
                        if *base_count >= MAX_ANCHORS_PER_PAGE {
                            continue;
                        }
                        *base_count += 1;
                        base
                    }
                }
            } else {
                canonical_url_and_host(&item.url).0
            };
            if !seen_in_provider.insert(canonical.clone()) {
                continue;
            }
            // Rank among this provider's distinct pages: its own duplicates take no position.
            let rank = seen_in_provider.len();
            let contribution = provider_weight / (RRF_K + rank as f64);

            if let Some(entry) = fused.get_mut(&canonical) {
                entry.score += contribution;
                entry.provider_hit_count += 1;
                entry.min_rank = entry.min_rank.min(rank);
                entry.first_provider_slot = entry.first_provider_slot.min(slot);
                if entry.title.is_empty() && !item.title.is_empty() {
                    entry.title = item.title;
                }
                merge_published_date(&mut entry.published_date, item.published_date);
                merge_snippets(
                    &mut entry.snippet,
                    &mut entry.extra_snippets,
                    item.snippet,
                    item.extra_snippets,
                    include_extra_snippets,
                    |_| {},
                );
            } else {
                let mut extras = Vec::new();
                if include_extra_snippets {
                    for extra in item.extra_snippets {
                        push_unique_extra(&mut extras, &item.snippet, extra);
                    }
                }
                fused.insert(
                    canonical.clone(),
                    FusedEntry {
                        canonical_url: canonical,
                        score: contribution,
                        provider_hit_count: 1,
                        min_rank: rank,
                        first_provider_slot: slot,
                        title: item.title,
                        url: item.url,
                        snippet: item.snippet,
                        published_date: item.published_date,
                        extra_snippets: extras,
                    },
                );
            }
        }
    }

    let mut ranked: Vec<FusedEntry> = fused.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.provider_hit_count.cmp(&a.provider_hit_count))
            .then_with(|| a.min_rank.cmp(&b.min_rank))
            .then_with(|| a.first_provider_slot.cmp(&b.first_provider_slot))
            .then_with(|| a.canonical_url.cmp(&b.canonical_url))
    });

    ranked
        .into_iter()
        .map(|entry| SearchResult {
            title: entry.title,
            url: entry.url,
            snippet: entry.snippet,
            published_date: entry.published_date,
            extra_snippets: entry.extra_snippets,
            alternate_urls: Vec::new(),
            is_image: false,
            note: None,
        })
        .collect()
}

/// Identity of a result page across providers. Case in the path is significant, and a trailing
/// slash denotes a directory named index.md. The scheme, a leading `www.`, and a mobile `m.`
/// label are not: providers disagree on them for the same page. A hash-route fragment
/// (`#/guide`, `#!/guide`) names a distinct page and is kept.
fn search_url_key(mut url: url::Url) -> String {
    let route = url
        .fragment()
        .filter(|f| f.starts_with('/') || f.starts_with("!/"))
        .map(str::to_owned);
    if url.path().ends_with("/index.md") {
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop();
        }
    }
    let normalized = normalize_crawl_url(&url);
    let Ok(normalized) = url::Url::parse(&normalized) else {
        return normalized;
    };
    let Some(host) = normalized.host_str() else {
        return normalized.to_string();
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let mut labels: Vec<&str> = host.split('.').collect();
    if labels.len() > 2 && labels[0] == "www" {
        labels.remove(0);
    }
    if labels.len() > 2 {
        if let Some(mobile) = labels[..labels.len() - 2]
            .iter()
            .position(|label| *label == "m" || *label == "mobile")
        {
            labels.remove(mobile);
        }
    }
    let mut key = format!("//{}", labels.join("."));
    if let Some(port) = normalized.port() {
        key.push_str(&format!(":{port}"));
    }
    key.push_str(normalized.path());
    if let Some(query) = normalized.query() {
        key.push('?');
        key.push_str(query);
    }
    if let Some(route) = route {
        key.push('#');
        key.push_str(&route);
    }
    key
}

fn merge_published_date(slot: &mut Option<String>, candidate: Option<String>) {
    if let Some(cand) = candidate {
        if slot
            .as_deref()
            .is_none_or(|e| !crate::calendar::is_iso_date(e) && crate::calendar::is_iso_date(&cand))
        {
            *slot = Some(cand);
        }
    }
}

fn sanitize_line_in_place(s: &mut String) {
    *s = crate::extract::sanitize_untrusted_single_line(s, usize::MAX);
}

fn sanitize_search_result(result: &mut SearchResult) {
    sanitize_line_in_place(&mut result.title);
    sanitize_line_in_place(&mut result.url);
    sanitize_line_in_place(&mut result.snippet);
    if let Some(date) = &mut result.published_date {
        sanitize_line_in_place(date);
        if date.trim().is_empty() {
            result.published_date = None;
        }
    }
    for extra in &mut result.extra_snippets {
        sanitize_line_in_place(extra);
    }
    result
        .extra_snippets
        .retain(|extra| !extra.trim().is_empty());
    for alt in &mut result.alternate_urls {
        sanitize_line_in_place(alt);
    }
    result.alternate_urls.retain(|alt| !alt.trim().is_empty());
}

fn sanitize_search_results(results: &mut [SearchResult]) {
    for result in results {
        sanitize_search_result(result);
    }
}

/// Collapse exact canonical-URL duplicates and near-duplicate URL aliases/cross-posts
/// (preserving higher-ranked items and recording distinct alias URLs in `alternate_urls`).
pub fn deduplicate_search_results(
    mut results: Vec<SearchResult>,
    limit: usize,
    include_extra_snippets: bool,
) -> (Vec<SearchResult>, usize) {
    sanitize_search_results(&mut results);
    deduplicate_sanitized_search_results(results, limit, include_extra_snippets)
}

fn deduplicate_sanitized_search_results(
    results: Vec<SearchResult>,
    limit: usize,
    include_extra_snippets: bool,
) -> (Vec<SearchResult>, usize) {
    struct KeptEntry {
        canonical_url: String,
        host: String,
        title_core: String,
        title_tokens: HashSet<String>,
        norm_snippet: String,
        result: SearchResult,
    }

    let mut kept: Vec<KeptEntry> = Vec::with_capacity(results.len().min(limit));
    let mut collapsed = 0usize;

    for item in results {
        let (canonical_url, host) = canonical_url_and_host(&item.url);
        let exact_idx = kept
            .iter()
            .position(|entry| entry.canonical_url == canonical_url);
        if let Some(idx) = exact_idx {
            collapsed += 1;
            let entry = &mut kept[idx];
            merge_published_date(&mut entry.result.published_date, item.published_date);
            merge_snippets(
                &mut entry.result.snippet,
                &mut entry.result.extra_snippets,
                item.snippet,
                item.extra_snippets,
                include_extra_snippets,
                |new_snip| entry.norm_snippet = normalize_dedup_text(new_snip),
            );
            continue;
        }

        let title_core = normalize_dedup_text(strip_title_brand_suffix(&item.title));
        let title_tokens = significant_title_tokens(&title_core);
        let norm_snippet = normalize_dedup_text(&item.snippet);

        let near_idx = kept.iter().position(|entry| {
            is_near_duplicate_result(
                entry.host == host,
                &entry.title_core,
                &entry.title_tokens,
                &entry.norm_snippet,
                &title_core,
                &title_tokens,
                &norm_snippet,
            )
        });
        if let Some(idx) = near_idx {
            collapsed += 1;
            let entry = &mut kept[idx];
            merge_published_date(&mut entry.result.published_date, item.published_date);
            if entry.result.alternate_urls.len() < MAX_ALTERNATE_URLS
                && !entry.result.alternate_urls.contains(&item.url)
            {
                entry.result.alternate_urls.push(item.url);
            }
            continue;
        }

        if kept.len() >= limit {
            continue;
        }
        kept.push(KeptEntry {
            canonical_url,
            host,
            title_core,
            title_tokens,
            norm_snippet,
            result: item,
        });
    }

    (kept.into_iter().map(|e| e.result).collect(), collapsed)
}

fn strip_title_brand_suffix(raw: &str) -> &str {
    let trimmed = raw.trim();
    [" | ", " — ", " – ", " :: ", " · ", " - "]
        .into_iter()
        .filter_map(|sep| trimmed.rsplit_once(sep))
        .max_by_key(|(head, _)| head.len())
        .map(|(head, suffix)| (head.trim_end(), suffix.trim()))
        .filter(|(head, suffix)| {
            head.chars().count() >= 12
                && !suffix.is_empty()
                && suffix.chars().count() <= 32
                && suffix.split_whitespace().count() <= 4
        })
        .map_or(trimmed, |(head, _)| head)
}

fn normalize_dedup_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn significant_title_tokens(norm_title: &str) -> HashSet<String> {
    norm_title
        .split_whitespace()
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_string)
        .collect()
}

fn shared_prefix_chars(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take(96)
        .take_while(|(x, y)| x == y)
        .count()
}

fn is_near_duplicate_result(
    same_host: bool,
    a_title: &str,
    a_tokens: &HashSet<String>,
    a_snippet: &str,
    b_title: &str,
    b_tokens: &HashSet<String>,
    b_snippet: &str,
) -> bool {
    if a_snippet.is_empty() || b_snippet.is_empty() {
        return false;
    }
    let prefix = shared_prefix_chars(a_snippet, b_snippet);
    if a_title == b_title && a_title.chars().count() >= 12 {
        let min_snip = a_snippet.chars().count().min(b_snippet.chars().count());
        if prefix >= 80
            || (prefix >= 48 && prefix * 5 >= min_snip * 3)
            || (min_snip >= 24 && a_snippet == b_snippet)
        {
            return true;
        }
    }
    // Case 2: the same text under a slightly tweaked title, with 96+ chars of verbatim shared
    // snippet prefix. Across hosts (a cross-post), >= 60% containment on significant title
    // tokens suffices. Pages on one host often share a boilerplate description, so there the
    // smaller title's tokens must all appear in the other (an alias URL, not a sibling page).
    if prefix < 96 || a_tokens.is_empty() || b_tokens.is_empty() {
        return false;
    }
    let overlap = a_tokens.intersection(b_tokens).count();
    let smaller = a_tokens.len().min(b_tokens.len());
    if same_host {
        overlap == smaller
    } else {
        overlap * 5 >= smaller * 3
    }
}

fn push_unique_extra(extras: &mut Vec<String>, primary_snippet: &str, candidate: String) {
    let trimmed = candidate.trim();
    if extras.len() < MAX_EXTRA_SNIPPETS
        && !trimmed.is_empty()
        && trimmed != primary_snippet
        && !extras.iter().any(|e| e == trimmed)
    {
        extras.push(trimmed.to_string());
    }
}

/// Evaluates budget standings once and returns ranked candidates, skipped providers,
/// and conserved providers from a single timestamp and state snapshot.
async fn evaluate_budget_plan(
    ctx: &RuntimeContext,
    order: &[ConcreteProvider],
    fingerprints: &BTreeMap<ConcreteProvider, String>,
    limit: usize,
    options: &SearchOptions,
) -> Result<BudgetPlan> {
    let policy = options.budget.unwrap_or_default();
    if policy == BudgetPolicy::Ignore {
        return Ok(BudgetPlan::passthrough(order));
    }
    let config = run_state_task(ctx, read_budget_config_strict).await?;
    let now_secs = now_unix_secs();
    let (mut standings, mut statuses) = (BTreeMap::new(), BTreeMap::new());
    for &p in order {
        let (standing, status) = config.view(
            p,
            fingerprints.get(&p).map(String::as_str),
            budget::estimated_cost(p, limit, options),
            now_secs,
        );
        standings.insert(p, (standing, status.as_ref().is_some_and(|s| s.paid)));
        if let Some(s) = status {
            statuses.insert(p, s);
        }
    }
    Ok(budget::rank(order, &standings, policy, now_secs, &statuses))
}

/// Refreshes usage-endpoint snapshots for configured providers whose snapshot is older than
/// the refresh TTL (or all of them with `force`). Failures are logged and recorded as attempts.
pub async fn refresh_stale_budgets(ctx: &RuntimeContext, usage: &UsageEndpoints, force: bool) {
    let Ok(resolved) = run_state_task(ctx, |dir| {
        auth::resolve_credentials(dir, CredentialProvider::SEARCH_PROVIDERS)
    })
    .await
    else {
        return;
    };
    refresh_stale_budgets_for_resolved(ctx, usage, force, &resolved).await;
}

/// Same as [`refresh_stale_budgets`], reusing already-resolved search credentials.
pub async fn refresh_stale_budgets_for_resolved(
    ctx: &RuntimeContext,
    usage: &UsageEndpoints,
    force: bool,
    resolved: &BTreeMap<CredentialProvider, ResolvedCredential>,
) {
    let (creds, fingerprints) = map_search_credentials(resolved);
    BudgetRefresh::stale(ctx, usage, force, &creds, &fingerprints)
        .await
        .run(ctx)
        .await;
}

struct BudgetRefreshJob<'a> {
    fence: credits::RefreshFence,
    provider: ConcreteProvider,
    key: &'a str,
    observed_fingerprint: Option<String>,
    secret: &'a str,
    recorded: AtomicBool,
}

/// Usage-endpoint refreshes for one search. Each result is stored as it arrives, so one slow
/// endpoint cannot discard another's snapshot.
#[derive(Default)]
struct BudgetRefresh<'a> {
    usage: Option<&'a UsageEndpoints>,
    jobs: Vec<BudgetRefreshJob<'a>>,
    generation: u64,
    started_ms: u64,
}

impl<'a> BudgetRefresh<'a> {
    async fn stale(
        ctx: &RuntimeContext,
        usage: &'a UsageEndpoints,
        force: bool,
        creds: &'a BTreeMap<ConcreteProvider, ResolvedCredential>,
        fingerprints: &'a BTreeMap<ConcreteProvider, String>,
    ) -> Self {
        if !creds.keys().copied().any(budget::reports_usage) {
            return Self::default();
        }
        let started_ms = state::now_epoch_ms();
        let Ok(state::HealthSnapshot {
            generation,
            health: entries,
            config,
        }) = run_state_task(ctx, state::read_health_snapshot).await
        else {
            return Self::default();
        };
        let jobs = creds
            .iter()
            .filter(|(&provider, _)| budget::reports_usage(provider))
            .filter_map(|(&provider, cred)| {
                let key = fingerprints.get(&provider)?;
                let entry = entries.get(provider.as_str());
                (force || budget::needs_refresh(entry, key, started_ms / 1_000)).then(|| {
                    BudgetRefreshJob {
                        fence: config.fence(provider, key),
                        provider,
                        key,
                        observed_fingerprint: entry.and_then(|e| e.key_fingerprint.clone()),
                        secret: cred.value.as_str(),
                        recorded: AtomicBool::new(false),
                    }
                })
            })
            .collect();
        Self {
            usage: Some(usage),
            jobs,
            generation,
            started_ms,
        }
    }

    async fn run(&self, ctx: &RuntimeContext) {
        let Some(usage) = self.usage else {
            return;
        };
        let refreshes = self
            .jobs
            .iter()
            .map(|job| async move {
                let outcome = budget::fetch_usage(ctx, job.provider, job.secret, usage).await;
                self.record(ctx, job, outcome).await;
            })
            .collect();
        crate::fetch::resources::join_all_futures(refreshes).await;
    }

    /// Records every endpoint that has not answered, so that a slow one delays a search once in a
    /// while instead of every time.
    async fn record_unfinished(&self, ctx: &RuntimeContext) {
        for job in &self.jobs {
            self.record(ctx, job, RefreshOutcome::Unanswered).await;
        }
    }

    async fn record(
        &self,
        ctx: &RuntimeContext,
        job: &BudgetRefreshJob<'_>,
        outcome: RefreshOutcome,
    ) {
        if job.recorded.swap(true, Ordering::Relaxed) {
            return;
        }
        let dir = ctx.config.state_dir.clone();
        let fence = job.fence;
        let (provider, key, observed_fingerprint, generation, started_ms) = (
            job.provider,
            job.key.to_string(),
            job.observed_fingerprint.clone(),
            self.generation,
            self.started_ms,
        );
        let now = state::now_epoch_secs();
        let _ = ctx
            .spawn_blocking_tracked(move || {
                let req = RefreshRequest {
                    fence,
                    provider,
                    key: &key,
                    observed_fingerprint: observed_fingerprint.as_deref(),
                    generation,
                    started_ms,
                };
                state::record_budget_refresh_sync(&dir, &req, outcome, now)
            })
            .await;
    }
}

async fn execute_concrete_provider(
    call: &SearchCall<'_>,
    provider: ConcreteProvider,
    secret: Option<&str>,
    limit: usize,
) -> Result<ProviderSuccess, ProviderFailure> {
    let ctx = call.runtime;
    let mut success = if provider == ConcreteProvider::DuckDuckGo {
        let effective_query = build_filtered_query(
            call.query,
            call.options.site.as_deref(),
            call.options.exclude_site.as_deref(),
            call.options.after.as_deref(),
        );
        search_ddg(
            ctx,
            &call.endpoints.ddg_url,
            &effective_query,
            limit,
            call.options.freshness,
        )
        .await
        .map(ProviderSuccess::new)?
    } else {
        let transport = SearchHttpTransport::from_context(ctx).map_err(|err| ProviderFailure {
            blocked: false,
            status: None,
            cooldown_secs: 60,
            message: format!("failed to initialize HTTP client: {err}"),
            timed_out: false,
        })?;
        execute_json_provider(&JsonProviderRequest {
            admission: providers::Admission {
                check: &call.check,
                dir: &ctx.config.state_dir,
                work: &ctx.background_work,
                commits: None,
                policy: call.policy_override,
                dispatched: None,
            },
            transport: &transport,
            timeout: ctx.config.timeout,
            provider,
            secret: secret.unwrap_or_default(),
            raw_query: call.query,
            limit,
            options: call.options,
            endpoints: call.endpoints,
        })
        .await?
    };
    sanitize_search_results(&mut success.results);
    Ok(success)
}

fn record_skipped_attempts(
    attempts: &mut Vec<ProviderAttempt>,
    recorded: &mut HashSet<ConcreteProvider>,
    skipped: Vec<SkippedProvider>,
) {
    attempts.extend(
        skipped
            .into_iter()
            .filter(|s| recorded.insert(s.provider))
            .map(|s| ProviderAttempt::Skipped {
                provider: s.provider,
                cooldown_remaining_secs: s.cooldown_remaining_secs,
                last_error_status: s.last_error_status,
            }),
    );
}

fn format_all_attempts_failed(attempts: &[ProviderAttempt]) -> String {
    if attempts.is_empty() {
        return "all search providers failed or are unavailable".to_string();
    }
    let details: Vec<String> = attempts
        .iter()
        .map(ProviderAttempt::format_summary)
        .collect();
    format!(
        "all search providers failed or are in cooldown: {}",
        details.join("; ")
    )
}

pub fn format_urls_only(response: &SearchResponse) -> String {
    response
        .results
        .iter()
        .map(|r| crate::extract::sanitize_terminal_line(&r.url))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_search_status_line(response: &SearchResponse, requested_limit: usize) -> String {
    format_search_status_line_with_count(response, response.results.len(), requested_limit)
}

pub fn format_search_status_line_with_count(
    response: &SearchResponse,
    result_count: usize,
    requested_limit: usize,
) -> String {
    let provider_part = if !response.providers_used.is_empty() {
        format!(
            "{} ({})",
            response.provider,
            response.providers_used.join(", ")
        )
    } else if !response.fallback_from.is_empty() {
        let entries: Vec<String> = response
            .fallback_from
            .iter()
            .map(|e| format!("{} ({})", e.provider, e.reason.as_str()))
            .collect();
        format!(
            "{} (fallback from {})",
            response.provider,
            entries.join(", ")
        )
    } else {
        response.provider.to_string()
    };
    let mut line = format!("Provider: {provider_part} | Results: {result_count}/{requested_limit}");
    if response.collapsed_duplicates > 0 {
        let noun = if response.collapsed_duplicates == 1 {
            "duplicate"
        } else {
            "duplicates"
        };
        line.push_str(&format!(
            " ({} {noun} collapsed)",
            response.collapsed_duplicates
        ));
    }
    for (cond, text) in [
        (
            response.site_dropped_results > 0,
            format!(" | Filtered: {} by site", response.site_dropped_results),
        ),
        (response.cached, " | Cached: true".to_string()),
        (
            response.estimated_credits.unwrap_or(0) > 0,
            format!(" | Credits: {}", response.estimated_credits.unwrap_or(0)),
        ),
        (
            response.paced_ms > 0,
            format!(" | Paced: {}ms", response.paced_ms),
        ),
    ] {
        if cond {
            line.push_str(&text);
        }
    }
    line.push_str(&format!(" | Time: {}ms", response.timing_ms));
    for warning in [
        response.surcharge_warning.as_deref(),
        response.warning.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        line.push_str(&format!(
            " | Warning: {}",
            crate::extract::sanitize_terminal_line(warning)
        ));
    }
    line
}

pub fn format_results(response: &SearchResponse) -> String {
    format_result_slice(&response.results)
}

pub fn format_result_slice(results: &[SearchResult]) -> String {
    if results.is_empty() {
        return "No results found.".to_string();
    }
    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        let title = crate::extract::sanitize_terminal_line(&r.title);
        let url = crate::extract::sanitize_terminal_line(&r.url);
        let date = r
            .published_date
            .as_deref()
            .map(crate::extract::sanitize_terminal_line)
            .filter(|d| !d.is_empty())
            .map_or_else(String::new, |d| format!(" ({d})"));
        out.push_str(&format!("{}. [{title}]({url}){date}\n", i + 1));
        let snippet = crate::extract::sanitize_terminal_text(&r.snippet);
        if !snippet.is_empty() {
            out.push_str(&format!("   {snippet}\n"));
        }
        let note = r
            .note
            .as_deref()
            .filter(|n| !n.is_empty())
            .or_else(|| (r.is_image || is_image_url(&r.url)).then_some(IMAGE_HIT_NOTE));
        if let Some(note) = note {
            out.push_str(&format!(
                "   [{}]\n",
                crate::extract::sanitize_terminal_line(note)
            ));
        }
        r.extra_snippets
            .iter()
            .map(|e| crate::extract::sanitize_terminal_text(e))
            .filter(|e| !e.is_empty())
            .for_each(|e| out.push_str(&format!("   > {e}\n")));
        let alts: Vec<_> = r
            .alternate_urls
            .iter()
            .map(|u| crate::extract::sanitize_terminal_line(u))
            .filter(|u| !u.is_empty())
            .collect();
        if !alts.is_empty() {
            out.push_str(&format!("   Also at: {}\n", alts.join(", ")));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn preparing_a_usage_refresh_never_blocks_the_async_worker_on_a_state_writer() {
        let dir = crate::test_state::TempStateDir::new();
        dir.write_private_file(state::SEARCH_GEN_NAME, "1\n");
        let ctx = RuntimeContext::new(crate::runtime::RuntimeConfig {
            state_dir: dir.path().to_owned(),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(dir.join("disabled")),
            ..Default::default()
        })
        .unwrap();
        let creds = BTreeMap::from([(
            ConcreteProvider::Tavily,
            ResolvedCredential {
                provider: CredentialProvider::Tavily,
                value: auth::SecretString::new("synthetic"),
                source: CredentialSource::Environment,
            },
        )]);
        let fps = BTreeMap::from([(ConcreteProvider::Tavily, key_fingerprint("synthetic"))]);
        let lock =
            crate::fs_private::acquire_private_lock(&dir.join(state::LOCK_FILE_NAME)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let ready = rx.recv_timeout(Duration::from_secs(3)).is_ok();
            drop(lock);
            ready
        });
        let usage = UsageEndpoints::default();
        let (refresh, _) = tokio::join!(biased;
            BudgetRefresh::stale(&ctx, &usage, true, &creds, &fps),
            async { let _ = tx.send(()); }
        );
        assert!(writer.join().unwrap());
        assert_eq!(refresh.generation, 1);
        assert_eq!(refresh.jobs.len(), 1);
        // No endpoint is queried.
    }

    #[test]
    fn snippets_normalize_whitespace_and_bound_unicode() {
        assert_eq!(bounded_snippet(" a   b\n c "), "a b c");
        assert_eq!(bounded_snippet(&"猫".repeat(1400)), "猫".repeat(1400));
        assert_eq!(
            bounded_snippet(&"猫".repeat(9000)),
            format!("{}…", "猫".repeat(1399))
        );
    }

    #[test]
    fn image_url_detection_and_formatting_flag_asset_paths_only() {
        for img in [
            "https://www.t-mobile.com/content/t-mix-plans-chart-1200x675-1.png",
            "https://cdn.example.org/chart.JPG?w=1200#top",
            "https://cdn.example.org/diagram.jpeg",
            "https://cdn.example.org/hero.webp",
            "https://cdn.example.org/anim.gif",
            "https://cdn.example.org/arch.svg?version=2",
        ] {
            assert!(is_image_url(img), "expected image URL: {img}");
        }
        for page in [
            "https://example.org/pricing",
            "https://example.org/chart.png.html",
            "https://example.org/assets/png",
            "https://example.org/.png",
            "https://example.org/docs/guide.pdf",
            "https://example.org/view?file=chart.png",
        ] {
            assert!(!is_image_url(page), "expected non-image URL: {page}");
        }
        let mut resp = SearchResponse::from_dispatch(
            "parallel",
            Vec::new(),
            vec![SearchResult {
                title: "Plan chart".into(),
                url: "https://example.org/plans.png".into(),
                snippet: "Visual table".into(),
                published_date: None,
                extra_snippets: vec![],
                alternate_urls: vec![],
                is_image: false,
                note: None,
            }],
            0,
            0,
            Vec::new(),
        );
        apply_post_filters_and_dedup("plans", &SearchOptions::default(), 5, &mut resp);
        assert!(resp.results[0].is_image);
        assert_eq!(resp.results[0].note.as_deref(), Some(IMAGE_HIT_NOTE));
        assert!(format_results(&resp).contains(IMAGE_HIT_NOTE));
    }

    #[test]
    fn social_posts_rank_last_unless_the_query_asks_for_them() {
        let ranked = |query: &str, site: Option<&str>| {
            let sites = site_constraints(query, site);
            let mut results: Vec<SearchResult> = [
                "https://www.facebook.com/groups/1",
                "https://old.reddit.com/r/space",
                "https://science.nasa.gov/parker",
                "https://notfacebook.com/a",
                "https://netflix.com/b",
            ]
            .iter()
            .map(|url| SearchResult {
                url: (*url).to_string(),
                title: "Parker probe".to_string(),
                snippet: String::new(),
                published_date: None,
                extra_snippets: Vec::new(),
                alternate_urls: Vec::new(),
                is_image: false,
                note: None,
            })
            .collect();
            demote_social_results(query, &sites, &mut results);
            results
                .iter()
                .map(|r| r.url.split('/').nth(2).unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let provider_order = [
            "www.facebook.com",
            "old.reddit.com",
            "science.nasa.gov",
            "notfacebook.com",
            "netflix.com",
        ];
        assert_eq!(
            ranked("parker solar probe speed", None),
            [
                "science.nasa.gov",
                "notfacebook.com",
                "netflix.com",
                "www.facebook.com",
                "old.reddit.com",
            ]
        );
        assert_eq!(
            ranked("parker probe Reddit?", None),
            [
                "old.reddit.com",
                "science.nasa.gov",
                "notfacebook.com",
                "netflix.com",
                "www.facebook.com",
            ]
        );
        assert_eq!(
            ranked("parker", Some("facebook.com,reddit.com")),
            provider_order
        );
        assert_eq!(ranked("parker site:reddit.com", None), provider_order);
    }

    #[test]
    fn spare_candidates_replace_social_posts_within_the_limit() {
        for read_results in [false, true] {
            let results = [
                ("https://facebook.com/1", "Parker Solar Probe record"),
                ("https://reddit.com/2", "Discussion of the solar probe"),
                ("https://dictionary.example/3", "Human: English meaning"),
                ("https://nasa.gov/4", "Parker mission page"),
            ]
            .map(|(url, title)| SearchResult {
                url: url.to_string(),
                title: title.to_string(),
                snippet: title.to_string(),
                published_date: None,
                extra_snippets: Vec::new(),
                alternate_urls: Vec::new(),
                is_image: false,
                note: None,
            });
            let mut response = SearchResponse::from_dispatch(
                "serper",
                vec!["serper"],
                results.to_vec(),
                0,
                0,
                Vec::new(),
            );
            let options = SearchOptions {
                read_results,
                ..SearchOptions::default()
            };
            apply_post_filters_and_dedup("parker solar probe", &options, 2, &mut response);
            let urls: Vec<&str> = response.results.iter().map(|r| r.url.as_str()).collect();
            // The off-topic page does not take the post's slot.
            assert_eq!(urls, ["https://nasa.gov/4", "https://facebook.com/1"]);
        }
    }

    #[test]
    fn markdown_index_keys_and_provider_fusion() {
        let key = |path: &str| {
            search_url_key(url::Url::parse(&format!("https://example.org{path}")).unwrap())
        };
        assert_eq!(key("/"), key("/index.md"));
        for suffix in ["index.md", "index.md?utm_source=x", "index.md#intro"] {
            assert_eq!(key("/foo/"), key(&format!("/foo/{suffix}")));
        }
        for suffix in ["index.MD", "index.md/", "index.md?v=2"] {
            assert_ne!(key("/foo/"), key(&format!("/foo/{suffix}")));
        }
        let item = |path: &str| SearchResult {
            title: path.into(),
            url: format!("https://example.org{path}"),
            snippet: String::new(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
            is_image: false,
            note: None,
        };
        let results = fuse_rrf(
            vec![
                (
                    0,
                    ConcreteProvider::Exa,
                    vec![item("/other"), item("/foo/")],
                ),
                (1, ConcreteProvider::Brave, vec![item("/foo/index.md")]),
            ],
            false,
            false,
            |_| 1.0,
        );
        assert_eq!(results.len(), 2);
        assert!(results[0].url.contains("/foo/"));
    }

    #[test]
    fn exact_queries_with_extra_snippets_put_snippetless_providers_last() {
        let order = auto_candidate_order(
            "\"ECONNRESET\" undici",
            &SearchOptions {
                extra_snippets: true,
                ..Default::default()
            },
        );
        assert_eq!(order[0], ConcreteProvider::Serper);
        assert_eq!(
            &order[5..],
            &[
                ConcreteProvider::Searxng,
                ConcreteProvider::Firecrawl,
                ConcreteProvider::DuckDuckGo
            ]
        );
    }

    #[test]
    fn semantic_fusion_lets_exa_lead_a_tie_it_would_lose_on_slot_order() {
        let item = |path: &str| SearchResult {
            title: path.into(),
            url: format!("https://example.org{path}"),
            snippet: String::new(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
            is_image: false,
            note: None,
        };
        let fused = |mode| {
            fuse_rrf(
                vec![
                    (0, ConcreteProvider::Brave, vec![item("/keyword")]),
                    (1, ConcreteProvider::Exa, vec![item("/neural")]),
                ],
                false,
                false,
                |provider| fusion_weight(provider, "how do crdts converge", mode),
            )
        };
        assert!(fused(SearchMode::Semantic)[0].url.ends_with("/neural"));
        assert!(fused(SearchMode::Auto)[0].url.ends_with("/keyword"));
    }

    #[test]
    fn factual_auto_prefers_serper_but_semantic_and_extra_snippets_prefer_tavily() {
        for (mode, extra_snippets, serper_first) in [
            (SearchMode::Auto, false, true),
            (SearchMode::Semantic, false, false),
            (SearchMode::Auto, true, false),
        ] {
            let order = auto_candidate_order(
                "Rust 1.94 release notes",
                &SearchOptions {
                    mode,
                    extra_snippets,
                    ..Default::default()
                },
            );
            let rank = |provider| order.iter().position(|p| *p == provider).unwrap();
            assert_eq!(
                rank(ConcreteProvider::Serper) < rank(ConcreteProvider::Tavily),
                serper_first
            );
        }
    }

    #[test]
    fn search_result_sanitization_strips_terminal_escapes_and_controls() {
        let raw = vec![
            SearchResult {
                title: "Rust\x1b[31m Guide\x1b[0m\r\nSpoof".into(),
                url: "https://example.org/docs\x1b]8;;evil\x07".into(),
                snippet: "Hello \x1b]52;c;ZGF0YQ==\x07\u{009B}2Jworld\x00\x7f".into(),
                published_date: Some("\u{009B}31m2025-05-01\x1b[0m\n".into()),
                extra_snippets: vec![
                    "\x1b[32mExtra\x1b[0m detail\x07".into(),
                    "\x1b]0;only-osc\x07".into(),
                ],
                alternate_urls: vec![
                    "https://mirror.example.org/docs\x1b[31m".into(),
                    "\x1b]0;drop\x07".into(),
                ],
                is_image: false,
                note: None,
            },
            SearchResult {
                title: "Second".into(),
                url: "https://example.org/second".into(),
                snippet: "Plain snippet".into(),
                published_date: Some("\x1b]0;only-escape\x07".into()),
                extra_snippets: vec![],
                alternate_urls: vec![],
                is_image: false,
                note: None,
            },
        ];

        let (deduped, collapsed) = deduplicate_search_results(raw, 5, true);
        assert_eq!(collapsed, 0);
        assert_eq!(deduped.len(), 2);

        assert_eq!(deduped[0].title, "Rust Guide Spoof");
        assert_eq!(deduped[0].url, "https://example.org/docs");
        assert_eq!(deduped[0].snippet, "Hello world");
        assert_eq!(deduped[0].published_date.as_deref(), Some("2025-05-01"));
        assert_eq!(deduped[0].extra_snippets, vec!["Extra detail"]);
        assert_eq!(
            deduped[0].alternate_urls,
            vec!["https://mirror.example.org/docs"]
        );
        assert_eq!(deduped[1].published_date, None);

        let json = serde_json::to_string(&deduped).unwrap();
        assert!(
            !json.contains("\\u001b") && !json.contains("\\u009b") && !json.contains("\\u0007")
        );

        // format_results also sanitizes synthetic SearchResponse inputs directly.
        let synthetic = SearchResponse {
            provider: "brave",
            providers_used: vec![],
            results: vec![SearchResult {
                title: "Evil\x1b[31mTitle\x1b[0m\r\nFake".into(),
                url: "https://example.org/\x1b]0;x\x07path".into(),
                snippet: "Body\x1b]52;c;abc\x07\roverwrite".into(),
                published_date: Some("2025-01-01\x1b[31m".into()),
                extra_snippets: vec!["\x1b[1mBold\x1b[0m".into()],
                alternate_urls: vec!["https://alt.example.org/\x1b[0m".into()],
                is_image: false,
                note: None,
            }],
            timing_ms: 1,
            paced_ms: 0,
            collapsed_duplicates: 0,
            site_dropped_results: 0,
            fallback_from: vec![],
            cached: false,
            estimated_credits: None,
            surcharge_warning: None,
            warning: None,
            site_source: None,
            history_id: None,
        };
        let rendered = format_results(&synthetic);
        assert!(!rendered.contains('\x1b') && !rendered.contains('\r'));
        assert!(rendered.contains("1. [EvilTitleFake](https://example.org/path) (2025-01-01)"));
        assert!(rendered.contains("   Body\noverwrite"));
        assert!(rendered.contains("   > Bold"));
        assert!(rendered.contains("   Also at: https://alt.example.org/"));
        assert_eq!(format_urls_only(&synthetic), "https://example.org/path");
    }

    #[test]
    fn firecrawl_gets_wider_search_hop_timeout_than_fast_providers() {
        assert_eq!(
            provider_hop_timeout(ConcreteProvider::Firecrawl),
            Duration::from_secs(15)
        );
        for provider in [
            ConcreteProvider::Brave,
            ConcreteProvider::Tavily,
            ConcreteProvider::Serper,
            ConcreteProvider::Exa,
            ConcreteProvider::Parallel,
            ConcreteProvider::Searxng,
            ConcreteProvider::DuckDuckGo,
        ] {
            assert_eq!(
                provider_hop_timeout(provider),
                Duration::from_secs(10),
                "unexpected hop timeout for {}",
                provider.as_str()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn collect_federated_attempts_respects_grace_boundary_and_slot_order() {
        let grace = Duration::from_millis(1_500);
        let mk_dispatch = |slot, provider, wait_ms, cost| ScheduledDispatch {
            reservation: ProviderReservation {
                slot,
                provider,
                fingerprint: Some(format!("fp-{slot}")),
                wait_ms,
                reservation_seq: (slot + 1) as u64,
                generation: 0,
            },
            sub_limit: 10,
            cost,
            dispatched: Arc::new(AtomicBool::new(false)),
        };
        let dispatches = vec![
            mk_dispatch(0, ConcreteProvider::Brave, 0, 1),
            mk_dispatch(1, ConcreteProvider::Serper, 0, 1),
            mk_dispatch(2, ConcreteProvider::Exa, 50, 1),
            mk_dispatch(3, ConcreteProvider::Tavily, 0, 2),
        ];

        let attempts = collect_federated_attempts(dispatches, grace, None, |r, dispatched| {
            let slot = r.slot;
            async move {
                dispatched.store(true, Ordering::Release);
                let dispatched_at = tokio::time::Instant::now();
                let (delay_ms, res) = match slot {
                    // Early failure must not start the grace window.
                    0 => (
                        10,
                        Err(ProviderFailure {
                            blocked: false,
                            status: Some(503),
                            cooldown_secs: 30,
                            message: "upstream unavailable".to_string(),
                            timed_out: false,
                        }),
                    ),
                    // Strictly inside the half-open grace window (2_000 + 1_500 = 3_500ms).
                    1 => (
                        3_499,
                        Ok(ProviderSuccess::new(vec![SearchResult {
                            title: "Serper".to_string(),
                            url: "https://serper.example/".to_string(),
                            snippet: "s".to_string(),
                            published_date: None,
                            extra_snippets: vec![],
                            alternate_urls: vec![],
                            is_image: false,
                            note: None,
                        }])),
                    ),
                    // First success anchors the grace deadline at 3_500ms.
                    2 => (
                        2_000,
                        Ok(ProviderSuccess::new(vec![SearchResult {
                            title: "Exa".to_string(),
                            url: "https://exa.example/".to_string(),
                            snippet: "e".to_string(),
                            published_date: None,
                            extra_snippets: vec![],
                            alternate_urls: vec![],
                            is_image: false,
                            note: None,
                        }])),
                    ),
                    // At/past grace boundary (3_500ms >= 3_500ms) must be abandoned regardless of
                    // whether timeout_at or join_next wins the poll tie.
                    3 => (3_500, Ok(ProviderSuccess::new(vec![]))),
                    _ => unreachable!(),
                };
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                (Some(dispatched_at), tokio::time::Instant::now(), res)
            }
        })
        .await;

        let slots: Vec<usize> = attempts.iter().map(|a| a.reservation.slot).collect();
        assert_eq!(slots, vec![0, 1, 2, 3]);

        let effects: Vec<ConvertedAttempt> = attempts
            .into_iter()
            .map(CompletedAttempt::into_effects)
            .collect();

        assert!(matches!(
            effects[0].dispatch_outcome,
            Some(DispatchOutcome::Failure {
                status: Some(503),
                cooldown_secs: 30
            })
        ));
        assert_eq!(
            effects[0].telemetry.as_ref().unwrap().outcome,
            ProviderCallOutcome::Failed
        );
        assert_eq!(effects[0].telemetry.as_ref().unwrap().credits, 0);
        assert_eq!(effects[0].failure_log, Some((Some(503), 10)));
        assert!(effects[0].success.is_none());

        assert!(matches!(
            effects[1].dispatch_outcome,
            Some(DispatchOutcome::Success)
        ));
        assert_eq!(
            effects[1].telemetry.as_ref().unwrap().outcome,
            ProviderCallOutcome::Succeeded
        );
        assert_eq!(effects[1].telemetry.as_ref().unwrap().timing_ms, 3_499);
        assert!(effects[1].failure_log.is_none());
        assert_eq!(effects[1].success.as_ref().map(|(s, _, _)| *s), Some(1));

        assert!(matches!(
            effects[2].dispatch_outcome,
            Some(DispatchOutcome::Success)
        ));
        assert_eq!(
            effects[2].telemetry.as_ref().unwrap().outcome,
            ProviderCallOutcome::Succeeded
        );
        assert_eq!(effects[2].telemetry.as_ref().unwrap().paced_ms, 50);
        assert_eq!(effects[2].telemetry.as_ref().unwrap().timing_ms, 2_000);
        assert_eq!(effects[2].success.as_ref().map(|(s, _, _)| *s), Some(2));

        // Dispatched abandoned attempt preserves estimated credits, emits zero
        // cooldown/failure-log writes, and carries zeroed timing/pacing fields.
        assert!(effects[3].dispatch_outcome.is_none());
        assert_eq!(
            effects[3].telemetry.as_ref().unwrap().outcome,
            ProviderCallOutcome::Abandoned
        );
        assert_eq!(
            effects[3].telemetry.as_ref().unwrap().history_outcome,
            "abandoned"
        );
        assert_eq!(effects[3].telemetry.as_ref().unwrap().status_code, None);
        assert_eq!(effects[3].telemetry.as_ref().unwrap().error_kind, None);
        assert_eq!(effects[3].telemetry.as_ref().unwrap().credits, 2);
        assert_eq!(effects[3].telemetry.as_ref().unwrap().paced_ms, 0);
        assert_eq!(effects[3].telemetry.as_ref().unwrap().timing_ms, 0);
        assert!(effects[3].failure_log.is_none());
        assert!(effects[3].success.is_none());
        assert_eq!(
            effects[3]
                .fallback
                .as_ref()
                .map(ProviderAttempt::fallback_reason),
            Some(FallbackReason::TimedOut)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_before_dispatch_records_zero_credits_and_zero_telemetry() {
        let grace = Duration::from_millis(1_500);
        let mk_dispatch = |slot, provider, wait_ms, cost| ScheduledDispatch {
            reservation: ProviderReservation {
                slot,
                provider,
                fingerprint: Some(format!("fp-{slot}")),
                wait_ms,
                reservation_seq: (slot + 1) as u64,
                generation: 0,
            },
            sub_limit: 10,
            cost,
            dispatched: Arc::new(AtomicBool::new(false)),
        };
        let dispatches = vec![
            mk_dispatch(0, ConcreteProvider::Serper, 0, 1),
            mk_dispatch(1, ConcreteProvider::Brave, 2_200, 1),
            mk_dispatch(2, ConcreteProvider::Exa, 0, 2),
        ];

        let attempts = collect_federated_attempts(dispatches, grace, None, |r, dispatched| {
            let slot = r.slot;
            let wait_ms = r.wait_ms;
            async move {
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
                dispatched.store(true, Ordering::Release);
                let dispatched_at = tokio::time::Instant::now();
                let delay = match slot {
                    0 => 10,
                    1 => 10,
                    2 => 5_000,
                    _ => unreachable!(),
                };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                (
                    Some(dispatched_at),
                    tokio::time::Instant::now(),
                    Ok(ProviderSuccess::new(vec![SearchResult {
                        title: "ok".to_string(),
                        url: "https://example.org/ok".to_string(),
                        snippet: "ok".to_string(),
                        published_date: None,
                        extra_snippets: vec![],
                        alternate_urls: vec![],
                        is_image: false,
                        note: None,
                    }])),
                )
            }
        })
        .await;

        let effects: Vec<ConvertedAttempt> = attempts
            .into_iter()
            .map(CompletedAttempt::into_effects)
            .collect();
        assert_eq!(
            effects[0].telemetry.as_ref().unwrap().outcome,
            ProviderCallOutcome::Succeeded
        );
        // Slot 1 slept past grace without dispatching HTTP -> zero request/credit telemetry.
        assert!(effects[1].telemetry.is_none());
        assert_eq!(
            effects[1]
                .fallback
                .as_ref()
                .map(ProviderAttempt::fallback_reason),
            Some(FallbackReason::TimedOut)
        );
        // Slot 2 dispatched before grace expired -> conservative estimated credits recorded.
        let dispatched_abandoned = effects[2].telemetry.as_ref().unwrap();
        assert_eq!(dispatched_abandoned.outcome, ProviderCallOutcome::Abandoned);
        assert_eq!(dispatched_abandoned.credits, 2);
    }

    #[test]
    fn fuse_rrf_preserves_distinct_destinations_for_read_mode() {
        let item = |url: &str| SearchResult {
            title: url.into(),
            url: url.into(),
            snippet: String::new(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
            is_image: false,
            note: None,
        };
        let input = vec![
            (
                0,
                ConcreteProvider::Brave,
                vec![
                    item("https://example.org/guide"),
                    item("https://example.org/guide#intro"),
                    item("https://example.org/guide#top"),
                ],
            ),
            (
                1,
                ConcreteProvider::Serper,
                vec![
                    item("https://example.org/guide/"),
                    item("https://m.example.org/guide"),
                ],
            ),
        ];

        let read_fused = fuse_rrf(input.clone(), false, true, |_| 1.0);
        let read_urls: HashSet<&str> = read_fused.iter().map(|r| r.url.as_str()).collect();
        // Distinct destinations plus distinct valid `#intro` survive; landmark `#top` collapses.
        assert_eq!(read_urls.len(), 4);
        assert!(read_urls.contains("https://example.org/guide"));
        assert!(read_urls.contains("https://example.org/guide#intro"));
        assert!(read_urls.contains("https://example.org/guide/"));
        assert!(read_urls.contains("https://m.example.org/guide"));

        let ordinary_fused = fuse_rrf(input, false, false, |_| 1.0);
        assert_eq!(ordinary_fused.len(), 1);
    }

    #[test]
    fn read_anchor_dedup_caps_anchors_per_page_and_never_crowds_out_distinct_domains() {
        let item = |url: &str| SearchResult {
            title: url.into(),
            url: url.into(),
            snippet: String::new(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
            is_image: false,
            note: None,
        };
        let raw = vec![
            item("https://docs.example.org/guide#a"),
            item("https://docs.example.org/guide#b"),
            item("https://docs.example.org/guide#c"),
            item("https://docs.example.org/guide#d"),
            item("https://other1.example.com/page"),
            item("https://other2.example.com/page"),
        ];

        // With count=3, distinct primary pages win so anchor-dense docs never crowd out other domains.
        let mut tight = raw.clone();
        let collapsed = retain_read_results_with_anchor_budget(&mut tight, 3);
        assert_eq!(collapsed, 1); // #d exceeded MAX_ANCHORS_PER_PAGE
        let urls: Vec<&str> = tight.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://docs.example.org/guide#a",
                "https://other1.example.com/page",
                "https://other2.example.com/page",
            ]
        );

        // With count=5, all 3 primary pages plus 2 secondary anchors (#b, #c) survive (capped at 3/page).
        let mut wide = raw;
        retain_read_results_with_anchor_budget(&mut wide, 5);
        let urls_wide: Vec<&str> = wide.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls_wide,
            vec![
                "https://docs.example.org/guide#a",
                "https://docs.example.org/guide#b",
                "https://docs.example.org/guide#c",
                "https://other1.example.com/page",
                "https://other2.example.com/page",
            ]
        );
    }
}
