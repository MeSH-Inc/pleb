pub mod budget;
pub mod cache;
pub mod onboarding;
pub mod providers;
pub mod read;
pub mod state;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

use crate::auth::{self, CredentialProvider, CredentialSource, ResolvedCredential};
use crate::calendar::now_unix_secs;
use crate::extract::url::normalize_crawl_url;
use crate::runtime::RuntimeContext;
use crate::stats::record_stats_async;
use crate::surface::SearchLimit;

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
    declare_user_budget, declare_user_budgets, read_budget_config, read_user_budgets, saved_policy,
    set_saved_policy, AllowancePeriod, BudgetConfig, BudgetDeclaration, BudgetPolicy, BudgetSource,
    BudgetStanding, BudgetStatus, UsageEndpoints, UserBudget,
};

use budget::BudgetPlan;
use providers::{
    execute_json_provider, search_ddg, ProviderFailure, ProviderSuccess, SearchHttpTransport,
};
use state::{
    is_cooldown_active, key_fingerprint, now_epoch_ms, now_epoch_secs,
    record_outcome_with_seq_sync, reserve_dispatch_with_seq_sync, reserve_explicit_sync,
    reserve_federated_sync, DispatchDecision, DispatchOutcome, RefreshOutcome, SkippedProvider,
};

const BRAVE_SEARCH_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const TAVILY_SEARCH_ENDPOINT: &str = "https://api.tavily.com/search";
const SERPER_SEARCH_ENDPOINT: &str = "https://google.serper.dev/search";
const EXA_SEARCH_ENDPOINT: &str = "https://api.exa.ai/search";
const FIRECRAWL_SEARCH_ENDPOINT: &str = "https://api.firecrawl.dev/v2/search";
const DDG_SEARCH_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
const MAX_EXTRA_SNIPPETS: usize = 5;
const MAX_ALTERNATE_URLS: usize = 3;
/// Reciprocal-rank-fusion constant. Lists here hold at most 20 results, so the usual k=60
/// flattened ranks until agreement alone decided order (two providers' 20th result beat one
/// provider's 1st); k=10 keeps a top hit above a pair of tail hits (1/11 > 2/30).
const RRF_K: f64 = 10.0;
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
            Self::Searxng => Some(CredentialProvider::Searxng),
            Self::DuckDuckGo => None,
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
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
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
    /// Minted history receipt ID (populated when opt-in history recorded this search; never serialized).
    #[serde(skip)]
    pub history_id: Option<String>,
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
        match self {
            Self::Skipped {
                provider,
                cooldown_remaining_secs,
                last_error_status,
            } => match last_error_status {
                Some(code) => format!(
                    "{}: skipped (cooldown {}s remaining, last HTTP {code})",
                    provider.as_str(),
                    cooldown_remaining_secs
                ),
                None => format!(
                    "{}: skipped (cooldown {}s remaining)",
                    provider.as_str(),
                    cooldown_remaining_secs
                ),
            },
            Self::BudgetSkipped { provider, reason } => {
                format!("{}: skipped ({reason})", provider.as_str())
            }
            Self::Failed {
                provider,
                status,
                message,
                ..
            } => match status {
                Some(code) => format!("{}: failed (HTTP {code}: {message})", provider.as_str()),
                None => format!("{}: failed ({message})", provider.as_str()),
            },
            Self::Empty { provider } => format!("{}: returned no results", provider.as_str()),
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
    let by_provider: HashMap<CredentialProvider, Option<&ResolvedCredential>> =
        CredentialProvider::SEARCH_PROVIDERS
            .iter()
            .copied()
            .map(|p| (p, resolved.get(&p)))
            .collect();
    build_search_provider_status_map(state_dir, &by_provider)
}

pub fn search_provider_statuses_from_results(
    state_dir: &Path,
    results: &[(CredentialProvider, Result<Option<ResolvedCredential>>)],
) -> Result<BTreeMap<String, SearchProviderStatus>> {
    let mut by_provider: HashMap<CredentialProvider, Option<&ResolvedCredential>> = HashMap::new();
    for (provider, res) in results {
        if !provider.is_search_provider() {
            continue;
        }
        match res {
            Ok(opt) => {
                by_provider.insert(*provider, opt.as_ref());
            }
            Err(err) => bail!("{err}"),
        }
    }
    build_search_provider_status_map(state_dir, &by_provider)
}

fn build_search_provider_status_map(
    state_dir: &Path,
    by_provider: &HashMap<CredentialProvider, Option<&ResolvedCredential>>,
) -> Result<BTreeMap<String, SearchProviderStatus>> {
    let health = provider_health_summary(state_dir)?;
    // Built-in free-tier defaults describe a key's credits, so they apply only once a key is set.
    let declared_budgets = read_user_budgets(state_dir);
    let mut effective_budgets = declared_budgets.clone();
    for &provider in ConcreteProvider::ALL {
        budget::apply_default_budget(&mut effective_budgets, provider);
    }
    let now_secs = now_unix_secs();

    let mut statuses = BTreeMap::new();
    for &provider in CredentialProvider::SEARCH_PROVIDERS {
        let cred = by_provider.get(&provider).copied().flatten();
        let name = provider.as_str();
        let entry = health.get(name);
        let cooldown_remaining_secs = match entry {
            Some(e) if e.cooldown_until_epoch_secs > now_secs => {
                let current_fp = cred.map(|r| key_fingerprint(r.value.as_str()));
                if is_cooldown_active(e, current_fp.as_deref(), now_secs) {
                    e.cooldown_until_epoch_secs.saturating_sub(now_secs)
                } else {
                    0
                }
            }
            _ => 0,
        };
        let (configured, source) = match cred {
            Some(r) => (true, Some(r.source)),
            None => (false, None),
        };
        let budget = ConcreteProvider::ALL
            .iter()
            .copied()
            .find(|c| c.credential_provider() == Some(provider))
            .and_then(|concrete| {
                let current_fp = cred.map(|r| key_fingerprint(r.value.as_str()));
                let cost = budget::estimated_cost(concrete, 10, &SearchOptions::default());
                let user_budgets = if cred.is_some() {
                    &effective_budgets
                } else {
                    &declared_budgets
                };
                budget::evaluate(
                    concrete,
                    entry,
                    user_budgets.get(name),
                    current_fp.as_deref(),
                    cost,
                    now_secs,
                )
                .1
            });
        statuses.insert(
            name.to_string(),
            SearchProviderStatus {
                configured,
                source,
                cooldown_remaining_secs,
                month_requests: entry.map(|e| e.month_requests).unwrap_or(0),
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
    let Some(raw) = published_date else {
        return false;
    };
    let trimmed = raw.trim();
    let Some(prefix) = trimmed.get(..10) else {
        return false;
    };
    crate::calendar::is_iso_date(prefix) && prefix < after
}

fn warn_site_drops(site: &str, dropped: usize) {
    if dropped > 0 {
        crate::log::warn!(
            "dropped {dropped} search result(s) outside site:{site} that the provider returned anyway"
        );
    }
}

pub fn build_effective_query(query: &str, site: Option<&str>) -> String {
    let sites = site.map(normalize_sites).unwrap_or_default();
    match sites.as_slice() {
        [] => query.to_string(),
        [single] => format!("site:{single} {}", query.trim()),
        many => {
            let clauses: Vec<String> = many.iter().map(|s| format!("site:{s}")).collect();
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
        let lower_existing = out.to_ascii_lowercase();
        for ex in normalize_sites(raw_ex) {
            let op = format!("-site:{ex}");
            if !lower_existing.contains(&op.to_ascii_lowercase()) {
                out.push(' ');
                out.push_str(&op);
            }
        }
    }
    if let Some(date) = after {
        let has_after = out.split_whitespace().any(|tok| {
            tok.get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("after:"))
        });
        if !has_after {
            out.push_str(" after:");
            out.push_str(date);
        }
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
    let mut tokens: Vec<String> = Vec::new();
    let mut stripped_any = false;
    for raw in query.split_whitespace() {
        let core = raw.trim_matches(|c| c == '(' || c == ')');
        if core.is_empty() {
            continue;
        }
        let lower = core.to_ascii_lowercase();
        if OPERATORS.iter().any(|op| lower.starts_with(op)) {
            stripped_any = true;
            continue;
        }
        if stripped_any && matches!(core, "OR" | "AND") {
            continue;
        }
        tokens.push(core.to_string());
    }
    // Drop leading/trailing dangling boolean operators if an operator preceded or followed them.
    while tokens
        .first()
        .is_some_and(|t| matches!(t.as_str(), "OR" | "AND"))
    {
        tokens.remove(0);
    }
    while tokens
        .last()
        .is_some_and(|t| matches!(t.as_str(), "OR" | "AND"))
    {
        tokens.pop();
    }
    let joined = tokens.join(" ");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Resolves positive site constraints for search-and-read, rejecting contradictory or empty
/// combinations of `--site` and inline `site:` operators.
pub fn resolve_search_read_sites(
    query: &str,
    site: Option<&str>,
) -> std::result::Result<Vec<String>, &'static str> {
    let sites = site_constraints(query, site);
    let inline = query
        .split_whitespace()
        .filter(|raw| {
            let token = raw.trim_matches(|c| c == '(' || c == ')');
            token
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("site:"))
        })
        .count();
    if (inline > 0 && site.is_some()) || ((inline > 0 || site.is_some()) && sites.is_empty()) {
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
    let encoded = crate::extract::url::percent_encode(query);
    let mut url = format!("{endpoint}?count={num_results}&q={encoded}");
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
    let encoded = crate::extract::url::percent_encode(query);
    let mut url = format!("{endpoint}?q={encoded}");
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
        let token = raw.trim_matches(|c: char| {
            matches!(
                c,
                '(' | ')' | ',' | ';' | '\'' | '"' | '[' | ']' | '?' | '!' | '`'
            )
        });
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
        .filter(|prefix| prefix.eq_ignore_ascii_case("cve-"))
        .and(token.get(4..))
    else {
        return false;
    };
    rest.split_once('-').is_some_and(|(year, id)| {
        year.len() == 4
            && year.bytes().all(|b| b.is_ascii_digit())
            && id.len() >= 4
            && id.bytes().all(|b| b.is_ascii_digit())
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
        name.strip_suffix(suffix).is_some_and(|stem| {
            stem.starts_with(|c: char| c.is_ascii_uppercase())
                && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    })
}

/// `main.rs:42`, `src/lib.rs:10:5`: a file name with a lettered extension, then a line number.
fn is_file_line(token: &str) -> bool {
    let Some((file, line)) = token.split_once(':') else {
        return false;
    };
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && (1..=5).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && ext.bytes().any(|b| b.is_ascii_alphabetic())
        && line.starts_with(|c: char| c.is_ascii_digit())
}

fn has_non_empty_quoted_phrase(query: &str) -> bool {
    let bytes = query.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'"') {
                let inner = &query[i + 1..i + 1 + rel_end];
                if let Some(first) = inner.chars().next() {
                    if !first.is_whitespace() {
                        return true;
                    }
                }
                i = i + 1 + rel_end + 1;
                continue;
            }
            break;
        }
        i += 1;
    }
    false
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_scope_operator(query: &str) -> bool {
    let bytes = query.as_bytes();
    for i in 1..bytes.len().saturating_sub(2) {
        if bytes[i] == b':'
            && bytes[i + 1] == b':'
            && is_ascii_word(bytes[i - 1])
            && is_ascii_word(bytes[i + 2])
        {
            return true;
        }
    }
    false
}

fn has_error_or_hex_token(query: &str) -> bool {
    let bytes = query.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !is_ascii_word(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_ascii_word(bytes[i]) {
            i += 1;
        }
        let token = &bytes[start..i];

        // \bE[0-9]{4}\b
        if token.len() == 5 && token[0] == b'E' && token[1..].iter().all(u8::is_ascii_digit) {
            return true;
        }
        // \bERR_[A-Z0-9_]{2,}\b
        if token.len() >= 6
            && token.starts_with(b"ERR_")
            && token[4..]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
        {
            return true;
        }
        // \b0x[0-9a-fA-F]{2,}\b (rejects 20x20 because whole word is "20x20")
        if token.len() >= 4
            && token[0] == b'0'
            && token[1] == b'x'
            && token[2..].iter().all(u8::is_ascii_hexdigit)
        {
            return true;
        }
    }
    false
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
    for raw_word in query.split_whitespace() {
        let token = raw_word.trim_matches(|c: char| {
            matches!(
                c,
                '(' | ')' | ',' | ';' | '\'' | '"' | '[' | ']' | '?' | '!' | ':'
            )
        });
        if !token.contains('/') {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        // Protocol versions (`HTTP/2`, `HTTP/1.1`) read as prose, not a path.
        if PROSE_SLASH_PAIRS.contains(&lower.as_str()) || lower.starts_with("http/") {
            continue;
        }
        let segments: Vec<&str> = token.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() < 2 {
            continue;
        }
        // Exclude pure numeric dates (2026/11, 2026/11/26) and ratios (50/50, 24/7).
        if segments
            .iter()
            .all(|seg| seg.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        return true;
    }
    false
}

fn auto_candidate_order(raw_query: &str, options: &SearchOptions) -> [ConcreteProvider; 7] {
    match (
        options.mode,
        is_lexical_needle(raw_query),
        options.extra_snippets,
    ) {
        (SearchMode::Semantic, _, _) => [
            ConcreteProvider::Exa,
            ConcreteProvider::Tavily,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Brave,
            ConcreteProvider::Serper,
            ConcreteProvider::Searxng,
            ConcreteProvider::DuckDuckGo,
        ],
        // An exact query that also wants extra snippets: providers that return none go last.
        (SearchMode::Exact, _, true) | (SearchMode::Auto, true, true) => [
            ConcreteProvider::Serper,
            ConcreteProvider::Brave,
            ConcreteProvider::Tavily,
            ConcreteProvider::Exa,
            ConcreteProvider::Searxng,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::DuckDuckGo,
        ],
        (SearchMode::Exact, _, false) | (SearchMode::Auto, true, false) => [
            ConcreteProvider::Searxng,
            ConcreteProvider::Serper,
            ConcreteProvider::Brave,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Tavily,
            ConcreteProvider::Exa,
            ConcreteProvider::DuckDuckGo,
        ],
        (SearchMode::Auto, false, true) => [
            ConcreteProvider::Brave,
            ConcreteProvider::Tavily,
            ConcreteProvider::Exa,
            ConcreteProvider::Serper,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Searxng,
            ConcreteProvider::DuckDuckGo,
        ],
        (SearchMode::Auto, false, false) => [
            ConcreteProvider::Searxng,
            ConcreteProvider::Brave,
            ConcreteProvider::Serper,
            ConcreteProvider::Firecrawl,
            ConcreteProvider::Tavily,
            ConcreteProvider::Exa,
            ConcreteProvider::DuckDuckGo,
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
/// size and mtime, and the provider and bundle variables. Values are hashed, never kept.
fn credential_inputs_fingerprint(state_dir: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    state_dir.hash(&mut hasher);
    for name in ["credentials.enc", "credentials.json"] {
        std::fs::metadata(state_dir.join(name))
            .ok()
            .map(|meta| (meta.len(), meta.modified().ok()))
            .hash(&mut hasher);
    }
    for provider in CredentialProvider::SEARCH_PROVIDERS {
        std::env::var_os(provider.env_var()).hash(&mut hasher);
    }
    for name in [auth::bundle::BUNDLE_ENV, "PLEB_NO_KEYCHAIN"] {
        std::env::var_os(name).hash(&mut hasher);
    }
    hasher.finish()
}

/// [`resolve_all_credentials`], reused for a few minutes while its inputs are unchanged, so
/// a long-lived MCP server does not unlock the Keychain vault on every search.
fn cached_credentials(state_dir: &Path) -> Result<Arc<SearchCredentials>> {
    let fingerprint = credential_inputs_fingerprint(state_dir);
    let mut cache = CREDENTIAL_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = cache.as_ref() {
        if cached.fingerprint == fingerprint && cached.at.elapsed() < CREDENTIAL_CACHE_TTL {
            return Ok(Arc::clone(&cached.value));
        }
    }
    let value = Arc::new(resolve_all_credentials(state_dir)?);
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
    let mut creds = BTreeMap::new();
    let mut fingerprints = BTreeMap::new();
    for (cp, cred) in resolved {
        let provider = match cp {
            CredentialProvider::Brave => ConcreteProvider::Brave,
            CredentialProvider::Tavily => ConcreteProvider::Tavily,
            CredentialProvider::Serper => ConcreteProvider::Serper,
            CredentialProvider::Exa => ConcreteProvider::Exa,
            CredentialProvider::Firecrawl => ConcreteProvider::Firecrawl,
            CredentialProvider::Searxng => ConcreteProvider::Searxng,
            _ => continue,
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
            "research-oriented results; second choice for semantic queries",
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
    let concrete = ConcreteProvider::ALL
        .iter()
        .copied()
        .find(|concrete| concrete.credential_provider() == Some(provider))
        .with_context(|| format!("{} is not a search provider", provider.as_str()))?;
    let options = SearchOptions {
        limit: "1".parse().expect("1 is within the search limit"),
        provider: SearchProvider::Auto,
        mode: SearchMode::Auto,
        freshness: None,
        site: None,
        exclude_site: None,
        after: None,
        extra_snippets: false,
        read_results: false,
        budget: Some(BudgetPolicy::Ignore),
        no_cache: true,
    };
    let mut probe_attempts = Vec::new();
    let explicit_cred = resolve_explicit_credential_pair(&ctx.config.state_dir, concrete, None)?;
    let response = search_explicit(
        ctx,
        concrete,
        "rust programming language",
        1,
        &options,
        &ProviderEndpoints::default(),
        explicit_cred.resolve(concrete, None),
        &mut probe_attempts,
    )
    .await?;
    Ok(response.results.len())
}

enum ExplicitCredential {
    None,
    Shared {
        fp: Option<String>,
    },
    Owned {
        cred: ResolvedCredential,
        fp: String,
    },
}

impl ExplicitCredential {
    fn fingerprint(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Shared { fp } => fp.as_deref(),
            Self::Owned { fp, .. } => Some(fp.as_str()),
        }
    }

    fn resolve<'a>(
        &'a self,
        provider: ConcreteProvider,
        shared: Option<&'a SearchCredentials>,
    ) -> (Option<&'a ResolvedCredential>, Option<String>) {
        match self {
            Self::None => (None, None),
            Self::Shared { fp } => (
                shared.and_then(|(creds, _)| creds.get(&provider)),
                fp.clone(),
            ),
            Self::Owned { cred, fp } => (Some(cred), Some(fp.clone())),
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
        if creds.contains_key(&provider) {
            let fp = fps.get(&provider).cloned().or_else(|| {
                creds
                    .get(&provider)
                    .map(|found| key_fingerprint(found.value.as_str()))
            });
            return Ok(ExplicitCredential::Shared { fp });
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
    Ok(ExplicitCredential::Owned { cred, fp })
}

pub async fn search(
    ctx: &RuntimeContext,
    query: &str,
    options: &SearchOptions,
) -> Result<SearchResponse> {
    search_with_endpoints(ctx, query, options, &ProviderEndpoints::live()).await
}

pub async fn search_with_endpoints(
    ctx: &RuntimeContext,
    query: &str,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
) -> Result<SearchResponse> {
    let read = options.read_results;
    let start = Instant::now();
    let count = options.limit.as_usize();
    // One blocking batch serves the saved budget policy, credential resolution (a Keychain
    // round trip when the vault is in use), usage refresh, and the pre-acquisition history
    // ticket off the async workers.
    let needs_saved_budget = options.budget.is_none();
    let explicit_provider = options.provider.concrete();
    let capture_hist = ctx.history_recording_allowed();
    let state_dir = ctx.config.state_dir.clone();
    let (resolved, explicit_cred, hist_ticket, saved_budget) = ctx
        .spawn_blocking_tracked(move || {
            let saved_budget = needs_saved_budget.then(|| budget::saved_policy(&state_dir));
            let hist_ticket = if capture_hist {
                crate::history::capture_history_ticket(&state_dir)
            } else {
                crate::history::HistoryTicket::DISABLED
            };
            let resolved = cached_credentials(&state_dir);
            let explicit_cred = explicit_provider.map(|concrete| {
                let shared = resolved.as_ref().ok().map(Arc::as_ref);
                resolve_explicit_credential_pair(&state_dir, concrete, shared)
            });
            (resolved, explicit_cred, hist_ticket, saved_budget)
        })
        .await
        .context("search credential resolution task failed")?;
    let resolved_options;
    let options = if let Some(policy) = saved_budget {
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
    let explicit_cred: Option<Result<ExplicitCredential>> = explicit_cred;

    let mode = match options.provider {
        SearchProvider::Auto => crate::stats::SearchModeKind::Auto,
        SearchProvider::Federated => crate::stats::SearchModeKind::Federated,
        _ => crate::stats::SearchModeKind::Explicit,
    };

    let cache_enabled =
        !options.no_cache && !cache::search_cache_disabled_by_env() && !ctx.is_authenticated();
    let cache_key = if cache_enabled {
        let mut fps: BTreeMap<ConcreteProvider, String> = match shared.as_deref() {
            Some((_, fingerprints)) => fingerprints.clone(),
            None => BTreeMap::new(),
        };
        if let (Some(concrete), Some(Ok(cred))) = (explicit_provider, explicit_cred.as_ref()) {
            if let Some(fp) = cred.fingerprint() {
                fps.entry(concrete).or_insert_with(|| fp.to_string());
            }
        }
        Some(cache::compute_cache_key(
            query,
            options,
            endpoints,
            &fps,
            providers::exa_search_type(),
        ))
    } else {
        None
    };

    if let Some(ref key) = cache_key {
        let now_secs = now_unix_secs();
        let state_dir_c = ctx.config.state_dir.clone();
        let key_c = key.clone();
        if let Some(mut hit) = ctx
            .spawn_blocking_tracked(move || {
                cache::lookup_cached_search(&state_dir_c, &key_c, now_secs)
            })
            .await
            .ok()
            .flatten()
        {
            hit.timing_ms = start.elapsed().as_millis() as u64;
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::SearchQuery {
                    surface: ctx.config.caller_surface,
                    mode,
                    ok: true,
                    cached: true,
                    timing_ms: hit.timing_ms,
                    paced_ms: 0,
                    collapsed_duplicates: hit.collapsed_duplicates as u64,
                    fallback_from: hit
                        .fallback_from
                        .iter()
                        .map(|entry| entry.provider.clone())
                        .collect(),
                },
            )
            .await;
            if hist_ticket.is_enabled() {
                let obs = build_search_history_observation(
                    query,
                    options,
                    Some(&hit),
                    Vec::new(),
                    true,
                    hit.timing_ms,
                    None,
                );
                hit.history_id = ctx
                    .record_history_with_ticket_async(hist_ticket, move |rec| {
                        rec.record_search(&obs)
                    })
                    .await;
            }
            return Ok(hit);
        }
    }

    let mut recorded_attempts: Vec<crate::history::SearchAttemptRecord> = Vec::new();
    let dispatch_res = {
        let dispatch = async {
            match options.provider {
                SearchProvider::Auto => {
                    let (creds, fingerprints) = shared.as_deref().expect("resolved for auto");
                    search_auto(
                        ctx,
                        query,
                        count,
                        options,
                        endpoints,
                        creds,
                        fingerprints,
                        &mut recorded_attempts,
                    )
                    .await
                }
                SearchProvider::Federated => {
                    let (creds, fingerprints) = shared.as_deref().expect("resolved for federated");
                    search_federated(
                        ctx,
                        query,
                        count,
                        options,
                        endpoints,
                        creds,
                        fingerprints,
                        &mut recorded_attempts,
                    )
                    .await
                }
                explicit => {
                    let provider = explicit.concrete().expect("explicit provider is concrete");
                    let cred_ref = explicit_cred.expect("explicit credential resolved")?;
                    let cred_pair = cred_ref.resolve(provider, shared.as_deref());
                    search_explicit(
                        ctx,
                        provider,
                        query,
                        count,
                        options,
                        endpoints,
                        cred_pair,
                        &mut recorded_attempts,
                    )
                    .await
                }
            }
        };
        // Usage refreshes run beside the search and inform the next routing decision only: they may
        // not hold the answer back for more than a short grace once the search itself is done.
        let refresh = match (&endpoints.usage, shared.as_deref()) {
            (Some(usage), Some((creds, fingerprints))) => {
                BudgetRefresh::stale(ctx, usage, false, creds, fingerprints)
            }
            _ => BudgetRefresh::default(),
        };
        let refreshing = refresh.run(ctx);
        tokio::pin!(dispatch);
        tokio::pin!(refreshing);
        let mut refreshed = false;
        let response = loop {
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
        response
    };
    let mut response = match dispatch_res {
        Ok(resp) => resp,
        Err(err) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::SearchQuery {
                    surface: ctx.config.caller_surface,
                    mode,
                    ok: false,
                    cached: false,
                    timing_ms,
                    paced_ms: 0,
                    collapsed_duplicates: 0,
                    fallback_from: Vec::new(),
                },
            )
            .await;
            if hist_ticket.is_enabled() {
                let obs = build_search_history_observation(
                    query,
                    options,
                    None,
                    recorded_attempts,
                    false,
                    timing_ms,
                    Some("search_error".to_string()),
                );
                ctx.record_history_with_ticket_async(hist_ticket, move |rec| {
                    rec.record_search(&obs)
                })
                .await;
            }
            return Err(err);
        }
    };
    let sites = site_constraints(query, options.site.as_deref());
    if !sites.is_empty() {
        let before = response.results.len();
        response.results.retain(|result| {
            if read {
                crate::policy::in_any_read_scope(&result.url, &sites)
            } else {
                crate::policy::result_matches_any_site(&result.url, &sites)
            }
        });
        let dropped = before - response.results.len();
        response.site_dropped_results = response.site_dropped_results.saturating_add(dropped);
        warn_site_drops(&sites.join(","), dropped);
    }
    let exclude_sites = exclude_site_constraints(query, options.exclude_site.as_deref());
    if !exclude_sites.is_empty() {
        let before = response.results.len();
        response
            .results
            .retain(|result| !crate::policy::result_matches_any_site(&result.url, &exclude_sites));
        let dropped = before - response.results.len();
        response.site_dropped_results = response.site_dropped_results.saturating_add(dropped);
    }
    if let Some(after) = options.after.as_deref() {
        response
            .results
            .retain(|result| !published_date_before(result.published_date.as_deref(), after));
    }
    let collapsed = if read {
        // Similar provider snippets can conceal a disagreement. Only collapse
        // the same URL, preserving the first occurrence and provider order.
        let mut seen = std::collections::HashSet::new();
        let before = response.results.len();
        response
            .results
            .retain(|r| seen.insert(crate::policy::read_destination(&r.url).to_owned()));
        let duplicates = before - response.results.len();
        response.results.truncate(count);
        duplicates
    } else {
        let (deduped, duplicates) =
            deduplicate_sanitized_search_results(response.results, count, options.extra_snippets);
        response.results = deduped;
        duplicates
    };
    for result in &mut response.results {
        result.snippet = bounded_snippet(&result.snippet);
    }
    response.collapsed_duplicates = collapsed;
    response.timing_ms = start.elapsed().as_millis() as u64;
    let mut response = if let Some(ref key) = cache_key {
        let state_dir_c = ctx.config.state_dir.clone();
        let key_c = key.clone();
        let shared = Arc::new(response);
        let resp_c = Arc::clone(&shared);
        let _ = ctx
            .spawn_blocking_tracked(move || {
                cache::store_cached_search(
                    &state_dir_c,
                    &key_c,
                    &resp_c,
                    cache::DEFAULT_SEARCH_CACHE_TTL_SECS,
                );
            })
            .await;
        Arc::unwrap_or_clone(shared)
    } else {
        response
    };
    record_stats_async(
        ctx,
        crate::stats::StatsEvent::SearchQuery {
            surface: ctx.config.caller_surface,
            mode,
            ok: true,
            cached: false,
            timing_ms: response.timing_ms,
            paced_ms: response.paced_ms,
            collapsed_duplicates: response.collapsed_duplicates as u64,
            fallback_from: response
                .fallback_from
                .iter()
                .map(|entry| entry.provider.clone())
                .collect(),
        },
    )
    .await;
    if hist_ticket.is_enabled() {
        let obs = build_search_history_observation(
            query,
            options,
            Some(&response),
            recorded_attempts,
            false,
            response.timing_ms,
            None,
        );
        response.history_id = ctx
            .record_history_with_ticket_async(hist_ticket, move |rec| rec.record_search(&obs))
            .await;
    }
    Ok(response)
}

fn search_mode_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Auto => "auto",
        SearchMode::Exact => "exact",
        SearchMode::Semantic => "semantic",
    }
}

fn exa_variant_label(provider: ConcreteProvider) -> Option<String> {
    exa_variant_for(provider).map(|v| match v {
        crate::stats::ExaVariant::Lite => "lite".to_string(),
        crate::stats::ExaVariant::Auto => "auto".to_string(),
    })
}

fn build_search_history_observation(
    query: &str,
    options: &SearchOptions,
    response: Option<&SearchResponse>,
    attempts: Vec<crate::history::SearchAttemptRecord>,
    cached: bool,
    timing_ms: u64,
    error_kind: Option<String>,
) -> crate::history::SearchObservation {
    let estimated_credits: u64 = if cached {
        0
    } else {
        attempts
            .iter()
            .fold(0u64, |acc, a| acc.saturating_add(a.estimated_credits))
    };
    let filters = crate::history::SearchFiltersReceipt {
        site: options.site.clone(),
        exclude_site: options.exclude_site.clone(),
        after: options.after.clone(),
        freshness: options.freshness.map(|f| f.time_range_param().to_string()),
        mode: Some(search_mode_label(options.mode).to_string()),
        limit: options.limit.as_usize(),
        read_results: options.read_results,
    };
    match response {
        Some(resp) => {
            let results = resp
                .results
                .iter()
                .enumerate()
                .map(|(idx, r)| crate::history::SearchResultReceipt {
                    rank: idx + 1,
                    url: r.url.clone(),
                    query_redacted: false,
                    title: r.title.clone(),
                    published_date: r.published_date.clone(),
                    snippet: (!r.snippet.is_empty()).then(|| r.snippet.clone()),
                    extra_snippet_count: r.extra_snippets.len(),
                    alternate_urls: r.alternate_urls.clone(),
                })
                .collect();
            crate::history::SearchObservation {
                query: query.to_string(),
                requested_provider: options.provider.as_str().to_string(),
                provider: Some(resp.provider.to_string()),
                providers_used: resp
                    .providers_used
                    .iter()
                    .map(|p| (*p).to_string())
                    .collect(),
                filters,
                ok: true,
                delivery: crate::history::DeliveryStatus::Returned,
                cached,
                timing_ms,
                estimated_credits,
                attempts,
                fallback_from: resp
                    .fallback_from
                    .iter()
                    .map(|e| format!("{}:{}", e.provider, e.reason.as_str()))
                    .collect(),
                total_results: resp.results.len(),
                collapsed_duplicates: resp.collapsed_duplicates,
                results,
                error_kind: None,
                explicit_id: None,
            }
        }
        None => crate::history::SearchObservation {
            query: query.to_string(),
            requested_provider: options.provider.as_str().to_string(),
            provider: None,
            providers_used: Vec::new(),
            filters,
            ok: false,
            delivery: crate::history::DeliveryStatus::Failed,
            cached: false,
            timing_ms,
            estimated_credits,
            attempts,
            fallback_from: Vec::new(),
            total_results: 0,
            collapsed_duplicates: 0,
            results: Vec::new(),
            error_kind,
            explicit_id: None,
        },
    }
}

fn exa_variant_for(provider: ConcreteProvider) -> Option<crate::stats::ExaVariant> {
    (provider == ConcreteProvider::Exa).then(|| match providers::exa_search_type() {
        "auto" => crate::stats::ExaVariant::Auto,
        _ => crate::stats::ExaVariant::Lite,
    })
}

fn bounded_snippet(text: &str) -> String {
    const LIMIT: usize = 500;
    let mut snippet = String::new();
    let mut space = false;
    let mut count = 0;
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

#[test]
fn snippets_normalize_whitespace_and_bound_unicode() {
    assert_eq!(bounded_snippet(" a   b\n c "), "a b c");
    assert_eq!(bounded_snippet(&"猫".repeat(500)), "猫".repeat(500));
    assert_eq!(
        bounded_snippet(&"猫".repeat(9000)),
        format!("{}…", "猫".repeat(499))
    );
}

struct SettledCall {
    provider: ConcreteProvider,
    fingerprint: Option<String>,
    reservation_seq: u64,
    sub_limit: usize,
    cost: u64,
    paced_ms: u64,
    timing_ms: u64,
}

async fn settle_provider_call(
    ctx: &RuntimeContext,
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
    call: SettledCall,
    result: Result<Option<budget::BudgetSnapshot>, &ProviderFailure>,
) -> Result<()> {
    let SettledCall {
        provider,
        fingerprint,
        reservation_seq,
        sub_limit,
        cost,
        paced_ms,
        timing_ms,
    } = call;
    match result {
        Ok(observed_budget) => {
            let dir = ctx.config.state_dir.clone();
            ctx.spawn_blocking_tracked(move || {
                record_outcome_with_seq_sync(
                    &dir,
                    provider,
                    fingerprint.as_deref(),
                    Some(reservation_seq),
                    DispatchOutcome::Success {
                        cost,
                        observed: observed_budget,
                    },
                    now_epoch_secs(),
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))??;
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::SearchProvider {
                    provider: provider.as_str().to_string(),
                    outcome: crate::stats::ProviderCallOutcome::Succeeded,
                    error_kind: None,
                    credits: cost,
                    exa_variant: exa_variant_for(provider),
                    paced_ms,
                    timing_ms,
                },
            )
            .await;
            attempt_log.push(crate::history::SearchAttemptRecord {
                provider: provider.as_str().to_string(),
                outcome: "succeeded".to_string(),
                status_code: Some(200),
                estimated_credits: cost,
                exa_variant: exa_variant_label(provider),
                sub_limit: Some(sub_limit),
                timing_ms,
                paced_ms,
            });
            Ok(())
        }
        Err(failure) => {
            let dir = ctx.config.state_dir.clone();
            let status = failure.status;
            let cooldown_secs = failure.cooldown_secs;
            let _ = ctx
                .spawn_blocking_tracked(move || {
                    record_outcome_with_seq_sync(
                        &dir,
                        provider,
                        fingerprint.as_deref(),
                        Some(reservation_seq),
                        DispatchOutcome::Failure {
                            status,
                            cooldown_secs,
                        },
                        now_epoch_secs(),
                    )
                })
                .await;
            record_search_provider_failure(ctx, provider, failure.status, paced_ms, timing_ms)
                .await;
            attempt_log.push(crate::history::SearchAttemptRecord {
                provider: provider.as_str().to_string(),
                outcome: crate::stats::provider_error_kind(failure.status).to_string(),
                status_code: failure.status,
                estimated_credits: 0,
                exa_variant: exa_variant_label(provider),
                sub_limit: Some(sub_limit),
                timing_ms,
                paced_ms,
            });
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn search_explicit(
    ctx: &RuntimeContext,
    provider: ConcreteProvider,
    raw_query: &str,
    count: usize,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
    cred_pair: (Option<&ResolvedCredential>, Option<String>),
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
) -> Result<SearchResponse> {
    let (cred_opt, fp_opt) = cred_pair;

    let reservation_seq = {
        let dir = ctx.config.state_dir.clone();
        let fp_c = fp_opt.clone();
        ctx.spawn_blocking_tracked(move || {
            reserve_explicit_sync(&dir, provider, fp_c.as_deref(), now_epoch_ms())
        })
        .await
        .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))??
    };
    let cost = budget::estimated_cost(provider, count, options);

    let call_start = Instant::now();
    let outcome = execute_concrete_provider(
        ctx,
        provider,
        cred_opt.map(|c| c.value.as_str()),
        raw_query,
        count,
        options,
        endpoints,
    )
    .await;
    let call_ms = call_start.elapsed().as_millis() as u64;
    let call = SettledCall {
        provider,
        fingerprint: fp_opt,
        reservation_seq,
        sub_limit: count,
        cost,
        paced_ms: 0,
        timing_ms: call_ms,
    };

    match outcome {
        Ok(ProviderSuccess {
            results,
            observed_budget,
            site_drops,
        }) => {
            settle_provider_call(ctx, attempt_log, call, Ok(observed_budget)).await?;
            Ok(SearchResponse {
                provider: provider.as_str(),
                providers_used: vec![],
                results,
                timing_ms: 0,
                paced_ms: 0,
                collapsed_duplicates: 0,
                site_dropped_results: site_drops,
                fallback_from: vec![],
                cached: false,
                history_id: None,
            })
        }
        Err(failure) => {
            settle_provider_call(ctx, attempt_log, call, Err(&failure)).await?;
            bail!("{}", failure.message);
        }
    }
}

async fn record_search_provider_failure(
    ctx: &RuntimeContext,
    provider: ConcreteProvider,
    status: Option<u16>,
    paced_ms: u64,
    timing_ms: u64,
) {
    record_stats_async(
        ctx,
        crate::stats::StatsEvent::SearchProvider {
            provider: provider.as_str().to_string(),
            outcome: crate::stats::provider_failure_outcome(status),
            error_kind: Some(crate::stats::provider_error_kind(status).to_string()),
            credits: 0,
            exa_variant: None,
            paced_ms,
            timing_ms,
        },
    )
    .await;
    crate::stats::record_failure_async(ctx, |surface| {
        crate::stats::PendingFailure::from_search_failure(
            surface,
            provider.as_str(),
            status,
            timing_ms,
        )
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn search_auto(
    ctx: &RuntimeContext,
    raw_query: &str,
    count: usize,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
    creds: &BTreeMap<ConcreteProvider, ResolvedCredential>,
    fingerprints: &BTreeMap<ConcreteProvider, String>,
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
) -> Result<SearchResponse> {
    let full_order = auto_candidate_order(raw_query, options);
    let intent_order: Vec<ConcreteProvider> = full_order
        .into_iter()
        .filter(|&p| p == ConcreteProvider::DuckDuckGo || creds.contains_key(&p))
        .collect();
    let BudgetPlan {
        ranked: configured_order,
        skipped: budget_skips,
        conserve,
    } = evaluate_budget_plan(ctx, &intent_order, fingerprints, count, options);
    if configured_order
        .iter()
        .any(|p| *p != ConcreteProvider::DuckDuckGo)
        && (!ctx.config.use_daemon || ctx.config.proxy.is_active() || ctx.is_authenticated())
    {
        let _ = ctx.http_client();
    }

    let timeout_ms = ctx.config.timeout.as_millis().min(u64::MAX as u128) as u64;
    // The fetch-sized `--timeout` bounds the whole chain; each hop gets at most
    // SEARCH_HOP_TIMEOUT, so one hung provider cannot use up every later candidate's time.
    let deadline = Instant::now() + ctx.config.timeout;
    let mut tried = Vec::new();
    let mut attempts: Vec<ProviderAttempt> = budget_skips
        .into_iter()
        .map(|s| ProviderAttempt::BudgetSkipped {
            provider: s.provider,
            reason: s.reason,
        })
        .collect();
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

        let decision = {
            let dir = ctx.config.state_dir.clone();
            let conserve_c = conserve.clone();
            let fps_c = fingerprints.clone();
            ctx.spawn_blocking_tracked(move || {
                reserve_dispatch_with_seq_sync(
                    &dir,
                    &remaining,
                    &conserve_c,
                    &fps_c,
                    now_epoch_ms(),
                    timeout_ms,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))??
        };

        let (provider, wait_ms, reservation_seq, skipped) = match decision {
            DispatchDecision::Selected {
                provider,
                wait_ms,
                reservation_seq,
                skipped,
            } => (provider, wait_ms, reservation_seq, skipped),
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

        let secret = creds.get(&provider).map(|c| c.value.as_str());
        let fp = fingerprints.get(&provider).cloned();
        let cost = budget::estimated_cost(provider, count, options);
        let hop =
            provider_hop_timeout(provider).min(deadline.saturating_duration_since(Instant::now()));
        let call_start = Instant::now();
        let outcome = tokio::time::timeout(
            hop,
            execute_concrete_provider(ctx, provider, secret, raw_query, count, options, endpoints),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ProviderFailure {
                status: None,
                cooldown_secs: 60,
                message: format!("no answer within {}ms", hop.as_millis()),
                timed_out: true,
            })
        });
        let call_ms = call_start.elapsed().as_millis() as u64;
        let call = SettledCall {
            provider,
            fingerprint: fp,
            reservation_seq,
            sub_limit: count,
            cost,
            paced_ms: wait_ms,
            timing_ms: call_ms,
        };
        match outcome {
            Ok(ProviderSuccess {
                results,
                observed_budget,
                site_drops,
            }) => {
                settle_provider_call(ctx, attempt_log, call, Ok(observed_budget)).await?;
                // Applying a site filter earlier must not cause a new metered
                // fallback when the free provider did return candidates.
                if results.is_empty() && site_drops == 0 && continues_past_empty(provider) {
                    // A self-hosted or scraped index can answer 200 with nothing when its
                    // upstream engines are blocked; a keyed provider may still find results.
                    attempts.push(ProviderAttempt::Empty { provider });
                    answered_empty.get_or_insert(provider);
                    tried.push(provider);
                    continue;
                }
                return Ok(auto_response(
                    provider,
                    results,
                    total_paced_ms,
                    site_drops,
                    &attempts,
                ));
            }
            Err(failure) => {
                crate::log::warn!(
                    "search provider {} failed ({}); trying next candidate",
                    provider.as_str(),
                    failure.message
                );
                settle_provider_call(ctx, attempt_log, call, Err(&failure)).await?;
                attempts.push(ProviderAttempt::Failed {
                    provider,
                    status: failure.status,
                    message: failure.message,
                    timed_out: failure.timed_out,
                });
                tried.push(provider);
            }
        }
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
    let mut fallback_from: Vec<FallbackEntry> = Vec::new();
    for attempt in attempts {
        let name = attempt.provider().as_str();
        if name != provider.as_str() && !fallback_from.iter().any(|entry| entry.provider == name) {
            fallback_from.push(FallbackEntry::new(name, attempt.fallback_reason()));
        }
    }
    SearchResponse {
        provider: provider.as_str(),
        providers_used: vec![],
        results,
        timing_ms: 0,
        paced_ms,
        collapsed_duplicates: 0,
        site_dropped_results,
        fallback_from,
        cached: false,
        history_id: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn search_federated(
    ctx: &RuntimeContext,
    raw_query: &str,
    count: usize,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
    creds: &BTreeMap<ConcreteProvider, ResolvedCredential>,
    fingerprints: &BTreeMap<ConcreteProvider, String>,
    attempt_log: &mut Vec<crate::history::SearchAttemptRecord>,
) -> Result<SearchResponse> {
    let all_configured: Vec<ConcreteProvider> = creds.keys().copied().collect();
    let timeout_ms = ctx.config.timeout.as_millis().min(u64::MAX as u128) as u64;
    let sub_limit = count.clamp(10, SearchLimit::MAX as usize);
    // `ranked` drops budget-skipped providers; `reserve_federated` applies its own preference
    // order and moves the `conserve` providers behind the rest.
    let BudgetPlan {
        ranked,
        skipped: budget_skips,
        conserve,
    } = evaluate_budget_plan(ctx, &all_configured, fingerprints, sub_limit, options);

    let reservation = {
        let dir = ctx.config.state_dir.clone();
        let fps_c = fingerprints.clone();
        ctx.spawn_blocking_tracked(move || {
            reserve_federated_sync(&dir, &ranked, &conserve, &fps_c, now_epoch_ms(), timeout_ms)
        })
        .await
        .map_err(|e| anyhow::anyhow!("search state task failed: {e}"))??
    };

    let mut attempts: Vec<ProviderAttempt> = budget_skips
        .into_iter()
        .map(|s| ProviderAttempt::BudgetSkipped {
            provider: s.provider,
            reason: s.reason,
        })
        .collect();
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
        .map(|(_, _, wait_ms, _)| *wait_ms)
        .max()
        .unwrap_or(0);
    let mut successes: Vec<(usize, ConcreteProvider, Vec<SearchResult>)> = Vec::new();
    let mut total_site_drops = 0usize;

    if reservation.selected.len() == 1 && reservation.selected[0].1 == ConcreteProvider::DuckDuckGo
    {
        let (slot, provider, _wait_ms, reservation_seq) = reservation.selected[0];
        let effective_query = build_filtered_query(
            raw_query,
            options.site.as_deref(),
            options.exclude_site.as_deref(),
            options.after.as_deref(),
        );
        let call_start = Instant::now();
        let ddg_res = search_ddg(
            ctx,
            &endpoints.ddg_url,
            &effective_query,
            sub_limit,
            options.freshness,
        )
        .await;
        let call_ms = call_start.elapsed().as_millis() as u64;
        let call = SettledCall {
            provider,
            fingerprint: None,
            reservation_seq,
            sub_limit,
            cost: 0,
            paced_ms: 0,
            timing_ms: call_ms,
        };
        match ddg_res {
            Ok(mut results) => {
                sanitize_search_results(&mut results);
                settle_provider_call(ctx, attempt_log, call, Ok(None)).await?;
                successes.push((slot, provider, results));
            }
            Err(failure) => {
                settle_provider_call(ctx, attempt_log, call, Err(&failure)).await?;
                attempts.push(ProviderAttempt::Failed {
                    provider,
                    status: failure.status,
                    message: failure.message,
                    timed_out: failure.timed_out,
                });
            }
        }
    } else {
        struct FederatedCallResult {
            slot: usize,
            provider: ConcreteProvider,
            wait_ms: u64,
            reservation_seq: u64,
            call_ms: u64,
            res: Result<ProviderSuccess, ProviderFailure>,
        }
        let transport = SearchHttpTransport::from_context(ctx)?;
        let mut join_set: JoinSet<FederatedCallResult> = JoinSet::new();

        let reservation_selected = reservation.selected;
        for &(slot, provider, wait_ms, reservation_seq) in &reservation_selected {
            let transport = transport.clone();
            let timeout = ctx.config.timeout.min(provider_hop_timeout(provider));
            let secret = creds
                .get(&provider)
                .map(|c| c.value.as_str().to_string())
                .unwrap_or_default();
            let raw_query = raw_query.to_string();
            let options = options.clone();
            let endpoints = endpoints.clone();
            join_set.spawn(async move {
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
                let call_start = Instant::now();
                let res = execute_json_provider(
                    &transport, timeout, provider, &secret, &raw_query, sub_limit, &options,
                    &endpoints,
                )
                .await;
                let call_ms = call_start.elapsed().as_millis() as u64;
                FederatedCallResult {
                    slot,
                    provider,
                    wait_ms,
                    reservation_seq,
                    call_ms,
                    res,
                }
            });
        }

        // Once one provider has answered, the rest get FEDERATED_GRACE to join the fusion;
        // a slow provider must not hold back an answer the others already gave.
        let mut pending: Vec<ConcreteProvider> = Vec::new();
        for (_, provider, _, _) in &reservation_selected {
            pending.push(*provider);
        }
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        loop {
            let next = match grace_deadline {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, join_set.join_next()).await {
                        Ok(next) => next,
                        Err(_) => {
                            join_set.abort_all();
                            break;
                        }
                    }
                }
                None => join_set.join_next().await,
            };
            let Some(joined) = next else {
                break;
            };
            let FederatedCallResult {
                slot,
                provider,
                wait_ms,
                reservation_seq,
                call_ms,
                res,
            } = match joined {
                Ok(item) => item,
                Err(err) => {
                    crate::log::warn!("federated search task panicked/cancelled: {err}");
                    continue;
                }
            };
            pending.retain(|&p| p != provider);
            let fp = fingerprints.get(&provider).cloned();
            let cost = budget::estimated_cost(provider, sub_limit, options);
            let call = SettledCall {
                provider,
                fingerprint: fp,
                reservation_seq,
                sub_limit,
                cost,
                paced_ms: wait_ms,
                timing_ms: call_ms,
            };
            match res {
                Ok(ProviderSuccess {
                    mut results,
                    observed_budget,
                    site_drops,
                }) => {
                    total_site_drops = total_site_drops.saturating_add(site_drops);
                    sanitize_search_results(&mut results);
                    grace_deadline
                        .get_or_insert_with(|| tokio::time::Instant::now() + FEDERATED_GRACE);
                    settle_provider_call(ctx, attempt_log, call, Ok(observed_budget)).await?;
                    successes.push((slot, provider, results));
                }
                Err(failure) => {
                    crate::log::warn!(
                        "federated search provider {} failed: {}",
                        provider.as_str(),
                        failure.message
                    );
                    settle_provider_call(ctx, attempt_log, call, Err(&failure)).await?;
                    attempts.push(ProviderAttempt::Failed {
                        provider,
                        status: failure.status,
                        message: failure.message,
                        timed_out: failure.timed_out,
                    });
                }
            }
        }
        // Abandoned requests may still be billed; they set no cooldown, since the provider
        // was only slower than the others, not failing.
        for provider in pending {
            let abandoned_cost = budget::estimated_cost(provider, sub_limit, options);
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::SearchProvider {
                    provider: provider.as_str().to_string(),
                    outcome: crate::stats::ProviderCallOutcome::Abandoned,
                    error_kind: None,
                    credits: abandoned_cost,
                    exa_variant: None,
                    paced_ms: 0,
                    timing_ms: 0,
                },
            )
            .await;
            attempt_log.push(crate::history::SearchAttemptRecord {
                provider: provider.as_str().to_string(),
                outcome: "abandoned".to_string(),
                status_code: None,
                estimated_credits: abandoned_cost,
                exa_variant: exa_variant_label(provider),
                sub_limit: Some(sub_limit),
                timing_ms: 0,
                paced_ms: 0,
            });
            attempts.push(ProviderAttempt::Failed {
                provider,
                status: None,
                message: format!(
                    "dropped: no answer within {}ms of the first provider",
                    FEDERATED_GRACE.as_millis()
                ),
                timed_out: true,
            });
        }
    }

    if successes.is_empty() {
        bail!("{}", format_all_attempts_failed(&attempts));
    }

    successes.sort_by_key(|(slot, _, _)| *slot);
    let providers_used: Vec<&'static str> = successes.iter().map(|(_, p, _)| p.as_str()).collect();
    let results = fuse_rrf(successes, options.extra_snippets, |provider| {
        fusion_weight(provider, raw_query, options.mode)
    });
    // Providers skipped for budget or cooldown, failed, or dropped, so none is a silent
    // omission (docs/34).
    let mut fallback_from: Vec<FallbackEntry> = Vec::new();
    for attempt in &attempts {
        let name = attempt.provider().as_str();
        if !providers_used.contains(&name)
            && !fallback_from.iter().any(|entry| entry.provider == name)
        {
            fallback_from.push(FallbackEntry::new(name, attempt.fallback_reason()));
        }
    }

    Ok(SearchResponse {
        provider: "federated",
        providers_used,
        results,
        timing_ms: 0,
        paced_ms: max_paced_ms,
        collapsed_duplicates: 0,
        site_dropped_results: total_site_drops,
        fallback_from,
        cached: false,
        history_id: None,
    })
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

fn merge_published_date(slot: &mut Option<String>, candidate: Option<String>) {
    let Some(cand) = candidate else {
        return;
    };
    match slot.as_deref() {
        None => *slot = Some(cand),
        Some(existing)
            if !crate::calendar::is_iso_date(existing) && crate::calendar::is_iso_date(&cand) =>
        {
            *slot = Some(cand)
        }
        _ => {}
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
        (SearchMode::Semantic, _, ConcreteProvider::Tavily) => 1.2,
        (_, true, ConcreteProvider::Serper) => 1.2,
        _ => 1.0,
    }
}

fn fuse_rrf(
    provider_results: Vec<(usize, ConcreteProvider, Vec<SearchResult>)>,
    include_extra_snippets: bool,
    weight: impl Fn(ConcreteProvider) -> f64,
) -> Vec<SearchResult> {
    let mut fused: HashMap<String, FusedEntry> = HashMap::new();

    for (slot, provider, results) in provider_results {
        let provider_weight = weight(provider);
        let mut seen_in_provider: HashSet<String> = HashSet::new();
        for item in results {
            let canonical = url::Url::parse(&item.url)
                .ok()
                .map(search_url_key)
                .unwrap_or_else(|| item.url.clone());

            if !seen_in_provider.insert(canonical.clone()) {
                continue;
            }
            // Rank among this provider's distinct pages: its own duplicates take no position.
            let rank = seen_in_provider.len();
            let contribution = provider_weight / (RRF_K + rank as f64);

            match fused.get_mut(&canonical) {
                Some(entry) => {
                    entry.score += contribution;
                    entry.provider_hit_count += 1;
                    entry.min_rank = entry.min_rank.min(rank);
                    entry.first_provider_slot = entry.first_provider_slot.min(slot);

                    if entry.title.is_empty() && !item.title.is_empty() {
                        entry.title = item.title;
                    }
                    merge_published_date(&mut entry.published_date, item.published_date);
                    if !item.snippet.is_empty() {
                        if item.snippet.len() > entry.snippet.len() {
                            let displaced = std::mem::replace(&mut entry.snippet, item.snippet);
                            if include_extra_snippets && !displaced.is_empty() {
                                push_unique_extra(
                                    &mut entry.extra_snippets,
                                    &entry.snippet,
                                    displaced,
                                );
                            }
                        } else if include_extra_snippets {
                            push_unique_extra(
                                &mut entry.extra_snippets,
                                &entry.snippet,
                                item.snippet,
                            );
                        }
                    }
                    if include_extra_snippets {
                        for extra in item.extra_snippets {
                            push_unique_extra(&mut entry.extra_snippets, &entry.snippet, extra);
                        }
                    }
                }
                None => {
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
        .filter(|fragment| fragment.starts_with('/') || fragment.starts_with("!/"))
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
        |_| 1.0,
    );
    assert_eq!(results.len(), 2);
    assert!(results[0].url.contains("/foo/"));
}

fn sanitize_search_result(result: &mut SearchResult) {
    if let std::borrow::Cow::Owned(cleaned) = crate::extract::sanitize_terminal_line(&result.title)
    {
        result.title = cleaned;
    }
    if let std::borrow::Cow::Owned(cleaned) = crate::extract::sanitize_terminal_line(&result.url) {
        result.url = cleaned;
    }
    crate::extract::strip_terminal_escapes_and_controls(&mut result.snippet);
    if let Some(date) = &mut result.published_date {
        if let std::borrow::Cow::Owned(cleaned) = crate::extract::sanitize_terminal_line(date) {
            *date = cleaned;
        }
        if date.trim().is_empty() {
            result.published_date = None;
        }
    }
    for extra in &mut result.extra_snippets {
        crate::extract::strip_terminal_escapes_and_controls(extra);
    }
    result
        .extra_snippets
        .retain(|extra| !extra.trim().is_empty());
    for alt in &mut result.alternate_urls {
        if let std::borrow::Cow::Owned(cleaned) = crate::extract::sanitize_terminal_line(alt) {
            *alt = cleaned;
        }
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
        let (canonical_url, host) = match url::Url::parse(&item.url) {
            Ok(parsed) => {
                let host = parsed
                    .host_str()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                (search_url_key(parsed), host)
            }
            Err(_) => (item.url.clone(), String::new()),
        };
        let exact_idx = kept
            .iter()
            .position(|entry| entry.canonical_url == canonical_url);
        if let Some(idx) = exact_idx {
            collapsed += 1;
            let entry = &mut kept[idx];
            merge_published_date(&mut entry.result.published_date, item.published_date);
            if entry.result.snippet.len() < item.snippet.len() {
                let norm_snippet = normalize_dedup_text(&item.snippet);
                let displaced = std::mem::replace(&mut entry.result.snippet, item.snippet);
                entry.norm_snippet = norm_snippet;
                if include_extra_snippets && !displaced.is_empty() {
                    push_unique_extra(
                        &mut entry.result.extra_snippets,
                        &entry.result.snippet,
                        displaced,
                    );
                }
            }
            if include_extra_snippets {
                for extra in item.extra_snippets {
                    push_unique_extra(
                        &mut entry.result.extra_snippets,
                        &entry.result.snippet,
                        extra,
                    );
                }
            }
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
    let trailing_split = [" | ", " — ", " – ", " :: ", " · ", " - "]
        .into_iter()
        .filter_map(|separator| trimmed.rsplit_once(separator))
        .max_by_key(|(head, _)| head.len());
    if let Some((head, suffix)) = trailing_split {
        let head = head.trim_end();
        let suffix = suffix.trim();
        if head.chars().count() >= 12
            && !suffix.is_empty()
            && suffix.chars().count() <= 32
            && suffix.split_whitespace().count() <= 4
        {
            return head;
        }
    }
    trimmed
}

fn normalize_dedup_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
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
        if prefix >= 80 {
            return true;
        }
        let min_snip = a_snippet.chars().count().min(b_snippet.chars().count());
        if (prefix >= 48 && prefix * 5 >= min_snip * 3)
            || (min_snip >= 24 && a_snippet == b_snippet)
        {
            return true;
        }
    }

    // Case 2: the same text under a slightly tweaked title, with 96+ chars of verbatim shared
    // snippet prefix. Across hosts (a cross-post), >= 60% containment on significant title
    // tokens suffices. Pages on one host often share a boilerplate description, so there the
    // smaller title's tokens must all appear in the other (an alias URL, not a sibling page).
    if prefix >= 96 && !a_tokens.is_empty() && !b_tokens.is_empty() {
        let overlap = a_tokens.intersection(b_tokens).count();
        let smaller = a_tokens.len().min(b_tokens.len());
        let contained = if same_host {
            overlap == smaller
        } else {
            overlap * 5 >= smaller * 3
        };
        if contained {
            return true;
        }
    }

    false
}

fn push_unique_extra(extras: &mut Vec<String>, primary_snippet: &str, candidate: String) {
    if extras.len() >= MAX_EXTRA_SNIPPETS {
        return;
    }
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed == primary_snippet || extras.iter().any(|e| e == trimmed) {
        return;
    }
    extras.push(trimmed.to_string());
}

/// Evaluates budget standings once and returns ranked candidates, skipped providers,
/// and conserved providers from a single timestamp and state snapshot.
fn evaluate_budget_plan(
    ctx: &RuntimeContext,
    order: &[ConcreteProvider],
    fingerprints: &BTreeMap<ConcreteProvider, String>,
    limit: usize,
    options: &SearchOptions,
) -> BudgetPlan {
    let policy = options.budget.unwrap_or_default();
    if policy == BudgetPolicy::Ignore {
        return BudgetPlan {
            ranked: order.to_vec(),
            skipped: Vec::new(),
            conserve: Vec::new(),
        };
    }
    let now_secs = now_unix_secs();
    let entries = state::read_health_entries(&ctx.config.state_dir);
    let user_budgets = budget::effective_user_budgets(&ctx.config.state_dir);
    let mut standings = BTreeMap::new();
    let mut statuses = BTreeMap::new();
    for &provider in order {
        let user = user_budgets.get(provider.as_str());
        let (standing, status) = budget::evaluate(
            provider,
            entries.get(provider.as_str()),
            user,
            fingerprints.get(&provider).map(String::as_str),
            budget::estimated_cost(provider, limit, options),
            now_secs,
        );
        standings.insert(provider, (standing, user.is_some_and(|u| u.paid)));
        if let Some(status) = status {
            statuses.insert(provider, status);
        }
    }
    budget::rank(order, &standings, policy, now_secs, &statuses)
}

/// Refreshes usage-endpoint snapshots for configured providers whose snapshot is older than
/// the refresh TTL (or all of them with `force`). Failures are logged and recorded as attempts.
pub async fn refresh_stale_budgets(ctx: &RuntimeContext, usage: &UsageEndpoints, force: bool) {
    let Ok(resolved) =
        auth::resolve_credentials(&ctx.config.state_dir, CredentialProvider::SEARCH_PROVIDERS)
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
        .run(ctx)
        .await;
}

struct BudgetRefreshJob<'a> {
    provider: ConcreteProvider,
    key: &'a str,
    secret: &'a str,
    usage: &'a UsageEndpoints,
    recorded: AtomicBool,
}

/// Usage-endpoint refreshes for one search. Each result is stored as it arrives, so one slow
/// endpoint cannot discard another's snapshot.
#[derive(Default)]
struct BudgetRefresh<'a> {
    jobs: Vec<BudgetRefreshJob<'a>>,
    started_ms: u64,
}

impl<'a> BudgetRefresh<'a> {
    fn stale(
        ctx: &RuntimeContext,
        usage: &'a UsageEndpoints,
        force: bool,
        creds: &'a BTreeMap<ConcreteProvider, ResolvedCredential>,
        fingerprints: &'a BTreeMap<ConcreteProvider, String>,
    ) -> Self {
        let started_ms = state::now_epoch_ms();
        let entries = state::read_health_entries(&ctx.config.state_dir);
        let jobs = creds
            .iter()
            .filter(|(&provider, _)| budget::reports_usage(provider))
            .filter_map(|(&provider, cred)| {
                let key = fingerprints.get(&provider)?;
                let entry = entries.get(provider.as_str());
                (force || budget::needs_refresh(entry, key, started_ms / 1_000)).then(|| {
                    BudgetRefreshJob {
                        provider,
                        key,
                        secret: cred.value.as_str(),
                        usage,
                        recorded: AtomicBool::new(false),
                    }
                })
            })
            .collect();
        Self { jobs, started_ms }
    }

    async fn run(&self, ctx: &RuntimeContext) {
        let refreshes = self
            .jobs
            .iter()
            .map(|job| async move {
                let outcome = budget::fetch_usage(ctx, job.provider, job.secret, job.usage).await;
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
        let (provider, key, started_ms) = (job.provider, job.key.to_string(), self.started_ms);
        let now = state::now_epoch_secs();
        let _ = ctx
            .spawn_blocking_tracked(move || {
                state::record_budget_refresh_sync(&dir, provider, &key, started_ms, outcome, now)
            })
            .await;
    }
}

async fn execute_concrete_provider(
    ctx: &RuntimeContext,
    provider: ConcreteProvider,
    secret: Option<&str>,
    raw_query: &str,
    limit: usize,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
) -> Result<ProviderSuccess, ProviderFailure> {
    let mut success = if provider == ConcreteProvider::DuckDuckGo {
        let effective_query = build_filtered_query(
            raw_query,
            options.site.as_deref(),
            options.exclude_site.as_deref(),
            options.after.as_deref(),
        );
        search_ddg(
            ctx,
            &endpoints.ddg_url,
            &effective_query,
            limit,
            options.freshness,
        )
        .await
        .map(ProviderSuccess::new)?
    } else {
        let transport = SearchHttpTransport::from_context(ctx).map_err(|err| ProviderFailure {
            status: None,
            cooldown_secs: 60,
            message: format!("failed to initialize HTTP client: {err}"),
            timed_out: false,
        })?;
        let secret = secret.unwrap_or_default();
        execute_json_provider(
            &transport,
            ctx.config.timeout,
            provider,
            secret,
            raw_query,
            limit,
            options,
            endpoints,
        )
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
    for s in skipped {
        if recorded.insert(s.provider) {
            attempts.push(ProviderAttempt::Skipped {
                provider: s.provider,
                cooldown_remaining_secs: s.cooldown_remaining_secs,
                last_error_status: s.last_error_status,
            });
        }
    }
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
            .map(|entry| format!("{} ({})", entry.provider, entry.reason.as_str()))
            .collect();
        format!(
            "{} (fallback from {})",
            response.provider,
            entries.join(", ")
        )
    } else {
        response.provider.to_string()
    };

    let results_part = if response.collapsed_duplicates > 0 {
        let noun = if response.collapsed_duplicates == 1 {
            "duplicate"
        } else {
            "duplicates"
        };
        format!(
            "{result_count}/{requested_limit} ({} {noun} collapsed)",
            response.collapsed_duplicates
        )
    } else {
        format!("{result_count}/{requested_limit}")
    };

    let dropped_part = if response.site_dropped_results > 0 {
        format!(" | Filtered: {} by site", response.site_dropped_results)
    } else {
        String::new()
    };
    let cached_part = if response.cached {
        " | Cached: true"
    } else {
        ""
    };
    if response.paced_ms > 0 {
        format!(
            "Provider: {provider_part} | Results: {results_part}{dropped_part}{cached_part} | Paced: {}ms | Time: {}ms",
            response.paced_ms, response.timing_ms
        )
    } else {
        format!(
            "Provider: {provider_part} | Results: {results_part}{dropped_part}{cached_part} | Time: {}ms",
            response.timing_ms
        )
    }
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
            .filter(|d| !d.is_empty());
        match date {
            Some(date) => {
                out.push_str(&format!("{}. [{}]({}) ({})\n", i + 1, title, url, date));
            }
            None => {
                out.push_str(&format!("{}. [{}]({})\n", i + 1, title, url));
            }
        }
        let snippet = crate::extract::sanitize_terminal_text(&r.snippet);
        if !snippet.is_empty() {
            out.push_str(&format!("   {snippet}\n"));
        }
        for extra in &r.extra_snippets {
            let extra = crate::extract::sanitize_terminal_text(extra);
            if !extra.is_empty() {
                out.push_str(&format!("   > {extra}\n"));
            }
        }
        if !r.alternate_urls.is_empty() {
            let alts: Vec<_> = r
                .alternate_urls
                .iter()
                .map(|u| crate::extract::sanitize_terminal_line(u))
                .filter(|u| !u.is_empty())
                .collect();
            if !alts.is_empty() {
                out.push_str(&format!("   Also at: {}\n", alts.join(", ")));
            }
        }
        out.push('\n');
    }
    out.trim_end().to_string()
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
        &order[4..],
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
    };
    let fused = |mode| {
        fuse_rrf(
            vec![
                (0, ConcreteProvider::Brave, vec![item("/keyword")]),
                (1, ConcreteProvider::Exa, vec![item("/neural")]),
            ],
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
        },
        SearchResult {
            title: "Second".into(),
            url: "https://example.org/second".into(),
            snippet: "Plain snippet".into(),
            published_date: Some("\x1b]0;only-escape\x07".into()),
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
    ];

    let (deduped, collapsed) = deduplicate_search_results(raw, 5, true);
    assert_eq!(collapsed, 0);
    assert_eq!(deduped.len(), 2);

    assert_eq!(deduped[0].title, "Rust GuideSpoof");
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
    assert!(!json.contains("\\u001b") && !json.contains("\\u009b") && !json.contains("\\u0007"));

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
        }],
        timing_ms: 1,
        paced_ms: 0,
        collapsed_duplicates: 0,
        site_dropped_results: 0,
        fallback_from: vec![],
        cached: false,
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
