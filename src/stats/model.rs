//! Data model for the local usage ledger (`docs/54`).
//!
//! Stores strictly bounded, non-PII aggregate counters per UTC day (`YYYY-MM-DD`).
//! Never stores URLs, hostnames, search queries, credentials, or error messages.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::context::CallerSurface;

pub(crate) const LEDGER_SCHEMA_VERSION: u32 = 1;
pub(crate) const STATS_CONFIG_SCHEMA_VERSION: u32 = 1;
pub const MAX_FAILURE_LOG_ENTRIES: usize = 200;
pub const DEFAULT_FAILURE_LOG_LIMIT: usize = 25;

/// Persistence mode for the bounded recent-failure diagnostic log (`<state_dir>/stats/failures.jsonl`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureLogMode {
    /// Record redacted `scheme://host[:port]/path` (query, fragment, and userinfo stripped).
    #[default]
    On,
    /// Record origin only (`scheme://host[:port]`, path stripped).
    Host,
    /// Disabled: never create or write `failures.jsonl`.
    Off,
}

impl FailureLogMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Host => "host",
            Self::Off => "off",
        }
    }

    pub fn parse_env(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "on" | "path" | "1" | "true" | "yes" => Some(Self::On),
            "host" | "host-only" | "host_only" | "origin" => Some(Self::Host),
            "off" | "0" | "false" | "no" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Where the active failure-log setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureLogConfigSource {
    Default,
    Config,
    Env,
}

impl FailureLogConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Config => "config",
            Self::Env => "env",
        }
    }
}

/// Persisted stats configuration stored at `<state_dir>/stats/config.json` (`0o600`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub failure_log: FailureLogMode,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self {
            schema_version: STATS_CONFIG_SCHEMA_VERSION,
            failure_log: FailureLogMode::On,
        }
    }
}

/// Effective stats configuration resolved from `PLEB_FAILURE_LOG`, `stats/config.json`, or default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveStatsConfig {
    pub failure_log: FailureLogMode,
    pub source: FailureLogConfigSource,
    pub persisted_failure_log: FailureLogMode,
    pub max_failure_entries: usize,
    pub config_path: String,
}

/// Operation category for one logged failure entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureOp {
    Fetch,
    Search,
    Extract,
    Crawl,
    Map,
}

impl FailureOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Search => "search",
            Self::Extract => "extract",
            Self::Crawl => "crawl",
            Self::Map => "map",
        }
    }
}

/// One bounded, redacted recent-failure record stored in `<state_dir>/stats/failures.jsonl`.
///
/// Never stores authenticated requests, credentials, query strings, URL fragments,
/// search queries, cookies, headers, or response bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureEntry {
    pub ts: u64,
    pub surface: CallerSurface,
    pub op: FailureOp,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub escalated: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub(crate) fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Coarse 4-bucket latency histogram (milliseconds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyBuckets {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lt_250ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ms_250_1000: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub s_1_3: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub gt_3s: u64,
}

impl LatencyBuckets {
    pub fn record(&mut self, timing_ms: u64) {
        if timing_ms < 250 {
            self.lt_250ms = self.lt_250ms.saturating_add(1);
        } else if timing_ms < 1_000 {
            self.ms_250_1000 = self.ms_250_1000.saturating_add(1);
        } else if timing_ms < 3_000 {
            self.s_1_3 = self.s_1_3.saturating_add(1);
        } else {
            self.gt_3s = self.gt_3s.saturating_add(1);
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.lt_250ms = self.lt_250ms.saturating_add(other.lt_250ms);
        self.ms_250_1000 = self.ms_250_1000.saturating_add(other.ms_250_1000);
        self.s_1_3 = self.s_1_3.saturating_add(other.s_1_3);
        self.gt_3s = self.gt_3s.saturating_add(other.gt_3s);
    }

    pub fn is_empty(&self) -> bool {
        self.lt_250ms == 0 && self.ms_250_1000 == 0 && self.s_1_3 == 0 && self.gt_3s == 0
    }
}

/// Count + total latency + histogram for one execution tier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimingBucket {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub count: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "LatencyBuckets::is_empty")]
    pub buckets: LatencyBuckets,
}

impl TimingBucket {
    pub fn record(&mut self, timing_ms: u64) {
        self.count = self.count.saturating_add(1);
        self.timing_ms = self.timing_ms.saturating_add(timing_ms);
        self.buckets.record(timing_ms);
    }

    pub fn merge(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
        self.buckets.merge(&other.buckets);
    }

    pub fn avg_ms(&self) -> Option<u64> {
        (self.count > 0).then(|| self.timing_ms / self.count)
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0 && self.timing_ms == 0 && self.buckets.is_empty()
    }
}

/// Top-level search query routing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchModeKind {
    Auto,
    Federated,
    Explicit,
}

/// Exa billing variant (`lite` = $4/1k, `auto` = $7/1k).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExaVariant {
    Lite,
    Auto,
}

/// Outcome of one provider search dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCallOutcome {
    Succeeded,
    Failed,
    RateLimited,
    QuotaExhausted,
    Abandoned,
}

/// Fetch completeness classification mirrored into the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchOutcomeKind {
    Complete,
    IncompleteShell,
    ImageOnlyDocument,
}

/// Evidence operation kinds recorded in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceOpKind {
    Init,
    Capture,
    Import,
    Outline,
    Read,
    Search,
    Diff,
    List,
    Verify,
    Delete,
}

/// Surgical read flags used on a fetch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurgicalFlags {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub focus: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sections: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub find: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outline: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offset: bool,
}

impl SurgicalFlags {
    pub fn any(self) -> bool {
        self.focus || self.sections || self.find || self.outline || self.offset
    }
}

/// One compact journal delta event (always serializes well below 4 KiB POSIX `PIPE_BUF`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum StatsEvent {
    SearchQuery {
        surface: CallerSurface,
        mode: SearchModeKind,
        ok: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cached: bool,
        timing_ms: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        paced_ms: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        collapsed_duplicates: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fallback_from: Vec<String>,
    },
    SearchProvider {
        provider: String,
        outcome: ProviderCallOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        credits: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exa_variant: Option<ExaVariant>,
        #[serde(default, skip_serializing_if = "is_zero")]
        paced_ms: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        timing_ms: u64,
    },
    Fetch {
        surface: CallerSurface,
        ok: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        raw: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        staged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strategy: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cached: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        escalated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<FetchOutcomeKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        raw_bytes: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        output_bytes: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        timing_ms: u64,
        #[serde(default, skip_serializing_if = "is_default_surgical")]
        surgical: SurgicalFlags,
    },
    Extract {
        surface: CallerSurface,
        ok: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pdf: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        raw_bytes: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        output_bytes: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        timing_ms: u64,
    },
    Crawl {
        surface: CallerSurface,
        ok: bool,
        #[serde(default, skip_serializing_if = "is_zero")]
        pages_crawled: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        pages_failed: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        urls_discovered: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        sitemaps_fetched: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        output_bytes: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        timing_ms: u64,
    },
    Map {
        surface: CallerSurface,
        ok: bool,
        #[serde(default, skip_serializing_if = "is_zero")]
        urls_found: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        from_sitemap: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        pages_attempted: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        timing_ms: u64,
    },
    Evidence {
        surface: CallerSurface,
        op: EvidenceOpKind,
        ok: bool,
    },
}

fn is_default_surgical(flags: &SurgicalFlags) -> bool {
    !flags.any()
}

/// One serialized line in `journal.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct JournalLine {
    pub ts: u64,
    pub e: StatsEvent,
}

/// Monthly rollup file stored at `<state_dir>/stats/YYYY-MM.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthlyLedger {
    pub schema_version: u32,
    pub month: String,
    #[serde(default)]
    pub days: BTreeMap<String, DailyBucket>,
}

impl MonthlyLedger {
    pub fn new(month: String) -> Self {
        Self {
            schema_version: LEDGER_SCHEMA_VERSION,
            month,
            days: BTreeMap::new(),
        }
    }
}

/// Search query aggregates for a day or merged window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQueryStats {
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub succeeded: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub auto: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub federated: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub explicit: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cli: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mcp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_duplicates: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fallback_queries: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub paced_ms: u64,
}

impl SearchQueryStats {
    pub fn merge(&mut self, other: &Self) {
        self.total = self.total.saturating_add(other.total);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.failed = self.failed.saturating_add(other.failed);
        self.auto = self.auto.saturating_add(other.auto);
        self.federated = self.federated.saturating_add(other.federated);
        self.explicit = self.explicit.saturating_add(other.explicit);
        self.cli = self.cli.saturating_add(other.cli);
        self.mcp = self.mcp.saturating_add(other.mcp);
        self.collapsed_duplicates = self
            .collapsed_duplicates
            .saturating_add(other.collapsed_duplicates);
        self.fallback_queries = self.fallback_queries.saturating_add(other.fallback_queries);
        self.cached = self.cached.saturating_add(other.cached);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
        self.paced_ms = self.paced_ms.saturating_add(other.paced_ms);
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Per-provider search stats for a day or merged window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDayStats {
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub succeeded: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rate_limited: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub quota_exhausted: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub abandoned: u64,
    #[serde(default)]
    pub credits: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub exa_lite_requests: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub exa_auto_requests: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fallback_from: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub paced_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "LatencyBuckets::is_empty")]
    pub latency: LatencyBuckets,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, u64>,
}

impl ProviderDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.failed = self.failed.saturating_add(other.failed);
        self.rate_limited = self.rate_limited.saturating_add(other.rate_limited);
        self.quota_exhausted = self.quota_exhausted.saturating_add(other.quota_exhausted);
        self.abandoned = self.abandoned.saturating_add(other.abandoned);
        self.credits = self.credits.saturating_add(other.credits);
        self.exa_lite_requests = self
            .exa_lite_requests
            .saturating_add(other.exa_lite_requests);
        self.exa_auto_requests = self
            .exa_auto_requests
            .saturating_add(other.exa_auto_requests);
        self.fallback_from = self.fallback_from.saturating_add(other.fallback_from);
        self.paced_ms = self.paced_ms.saturating_add(other.paced_ms);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
        self.latency.merge(&other.latency);
        for (kind, count) in &other.errors {
            let entry = self.errors.entry(kind.clone()).or_insert(0);
            *entry = entry.saturating_add(*count);
        }
    }

    pub fn avg_ms(&self) -> Option<u64> {
        let timed = self
            .succeeded
            .saturating_add(self.failed)
            .saturating_add(self.rate_limited.saturating_add(self.quota_exhausted));
        (timed > 0).then(|| self.timing_ms / timed)
    }
}

/// Search stats for a day or merged window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchDayStats {
    #[serde(default, skip_serializing_if = "SearchQueryStats::is_empty")]
    pub queries: SearchQueryStats,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderDayStats>,
}

impl SearchDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.queries.merge(&other.queries);
        for (provider, stats) in &other.providers {
            self.providers
                .entry(provider.clone())
                .or_default()
                .merge(stats);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queries.is_empty() && self.providers.is_empty()
    }
}

/// Per-strategy fetch counts and total timing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyStats {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub count: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
}

impl StrategyStats {
    pub fn merge(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        self.failed = self.failed.saturating_add(other.failed);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
    }
}

/// Fetch completeness outcomes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchOutcomeCounts {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub complete: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub incomplete_shell: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub image_only_document: u64,
}

impl FetchOutcomeCounts {
    pub fn merge(&mut self, other: &Self) {
        self.complete = self.complete.saturating_add(other.complete);
        self.incomplete_shell = self.incomplete_shell.saturating_add(other.incomplete_shell);
        self.image_only_document = self
            .image_only_document
            .saturating_add(other.image_only_document);
    }

    pub fn is_empty(&self) -> bool {
        self.complete == 0 && self.incomplete_shell == 0 && self.image_only_document == 0
    }
}

/// Surgical read usage counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurgicalCounts {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub focus: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sections: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub find: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub outline: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub offset: u64,
}

impl SurgicalCounts {
    pub fn record(&mut self, flags: SurgicalFlags) {
        if flags.any() {
            self.total = self.total.saturating_add(1);
            if flags.focus {
                self.focus = self.focus.saturating_add(1);
            }
            if flags.sections {
                self.sections = self.sections.saturating_add(1);
            }
            if flags.find {
                self.find = self.find.saturating_add(1);
            }
            if flags.outline {
                self.outline = self.outline.saturating_add(1);
            }
            if flags.offset {
                self.offset = self.offset.saturating_add(1);
            }
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.total = self.total.saturating_add(other.total);
        self.focus = self.focus.saturating_add(other.focus);
        self.sections = self.sections.saturating_add(other.sections);
        self.find = self.find.saturating_add(other.find);
        self.outline = self.outline.saturating_add(other.outline);
        self.offset = self.offset.saturating_add(other.offset);
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Latency split across cache / network / browser tiers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchTierLatency {
    #[serde(default, skip_serializing_if = "TimingBucket::is_empty")]
    pub cache: TimingBucket,
    #[serde(default, skip_serializing_if = "TimingBucket::is_empty")]
    pub network: TimingBucket,
    #[serde(default, skip_serializing_if = "TimingBucket::is_empty")]
    pub browser: TimingBucket,
}

impl FetchTierLatency {
    pub fn merge(&mut self, other: &Self) {
        self.cache.merge(&other.cache);
        self.network.merge(&other.network);
        self.browser.merge(&other.browser);
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty() && self.network.is_empty() && self.browser.is_empty()
    }
}

/// Fetch stats for a day or merged window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchDayStats {
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub succeeded: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cli: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mcp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub raw: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub staged: u64,
    #[serde(default)]
    pub cache_hits: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_hit_bytes: u64,
    #[serde(default)]
    pub escalated: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub escalated_succeeded: u64,
    #[serde(default)]
    pub raw_bytes: u64,
    #[serde(default)]
    pub output_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "SurgicalCounts::is_empty")]
    pub surgical: SurgicalCounts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub strategies: BTreeMap<String, StrategyStats>,
    #[serde(default, skip_serializing_if = "FetchOutcomeCounts::is_empty")]
    pub outcomes: FetchOutcomeCounts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "FetchTierLatency::is_empty")]
    pub latency_by_tier: FetchTierLatency,
}

impl FetchDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.total = self.total.saturating_add(other.total);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.failed = self.failed.saturating_add(other.failed);
        self.cli = self.cli.saturating_add(other.cli);
        self.mcp = self.mcp.saturating_add(other.mcp);
        self.raw = self.raw.saturating_add(other.raw);
        self.staged = self.staged.saturating_add(other.staged);
        self.cache_hits = self.cache_hits.saturating_add(other.cache_hits);
        self.cache_hit_bytes = self.cache_hit_bytes.saturating_add(other.cache_hit_bytes);
        self.escalated = self.escalated.saturating_add(other.escalated);
        self.escalated_succeeded = self
            .escalated_succeeded
            .saturating_add(other.escalated_succeeded);
        self.raw_bytes = self.raw_bytes.saturating_add(other.raw_bytes);
        self.output_bytes = self.output_bytes.saturating_add(other.output_bytes);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
        self.surgical.merge(&other.surgical);
        for (name, st) in &other.strategies {
            self.strategies.entry(name.clone()).or_default().merge(st);
        }
        self.outcomes.merge(&other.outcomes);
        for (kind, count) in &other.errors {
            let entry = self.errors.entry(kind.clone()).or_insert(0);
            *entry = entry.saturating_add(*count);
        }
        self.latency_by_tier.merge(&other.latency_by_tier);
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Offline extraction stats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractDayStats {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub succeeded: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cli: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mcp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pdf: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub raw_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, u64>,
}

impl ExtractDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.total = self.total.saturating_add(other.total);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.failed = self.failed.saturating_add(other.failed);
        self.cli = self.cli.saturating_add(other.cli);
        self.mcp = self.mcp.saturating_add(other.mcp);
        self.pdf = self.pdf.saturating_add(other.pdf);
        self.raw_bytes = self.raw_bytes.saturating_add(other.raw_bytes);
        self.output_bytes = self.output_bytes.saturating_add(other.output_bytes);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
        for (kind, count) in &other.errors {
            let entry = self.errors.entry(kind.clone()).or_insert(0);
            *entry = entry.saturating_add(*count);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Crawl stats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrawlDayStats {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub succeeded: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cli: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mcp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pages_crawled: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pages_failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub urls_discovered: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sitemaps_fetched: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
}

impl CrawlDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.runs = self.runs.saturating_add(other.runs);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.failed = self.failed.saturating_add(other.failed);
        self.cli = self.cli.saturating_add(other.cli);
        self.mcp = self.mcp.saturating_add(other.mcp);
        self.pages_crawled = self.pages_crawled.saturating_add(other.pages_crawled);
        self.pages_failed = self.pages_failed.saturating_add(other.pages_failed);
        self.urls_discovered = self.urls_discovered.saturating_add(other.urls_discovered);
        self.sitemaps_fetched = self.sitemaps_fetched.saturating_add(other.sitemaps_fetched);
        self.output_bytes = self.output_bytes.saturating_add(other.output_bytes);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
    }

    pub fn is_empty(&self) -> bool {
        self.runs == 0
    }
}

/// Map stats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapDayStats {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub succeeded: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cli: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mcp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub urls_found: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub from_sitemap: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pages_attempted: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub timing_ms: u64,
}

impl MapDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.runs = self.runs.saturating_add(other.runs);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.failed = self.failed.saturating_add(other.failed);
        self.cli = self.cli.saturating_add(other.cli);
        self.mcp = self.mcp.saturating_add(other.mcp);
        self.urls_found = self.urls_found.saturating_add(other.urls_found);
        self.from_sitemap = self.from_sitemap.saturating_add(other.from_sitemap);
        self.pages_attempted = self.pages_attempted.saturating_add(other.pages_attempted);
        self.timing_ms = self.timing_ms.saturating_add(other.timing_ms);
    }

    pub fn is_empty(&self) -> bool {
        self.runs == 0
    }
}

/// Evidence operation stats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceDayStats {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cli: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mcp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub inits: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub captures: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub imports: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub outlines: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reads: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub searches: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub diffs: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lists: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub verifies: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deletes: u64,
}

impl EvidenceDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.total = self.total.saturating_add(other.total);
        self.failed = self.failed.saturating_add(other.failed);
        self.cli = self.cli.saturating_add(other.cli);
        self.mcp = self.mcp.saturating_add(other.mcp);
        self.inits = self.inits.saturating_add(other.inits);
        self.captures = self.captures.saturating_add(other.captures);
        self.imports = self.imports.saturating_add(other.imports);
        self.outlines = self.outlines.saturating_add(other.outlines);
        self.reads = self.reads.saturating_add(other.reads);
        self.searches = self.searches.saturating_add(other.searches);
        self.diffs = self.diffs.saturating_add(other.diffs);
        self.lists = self.lists.saturating_add(other.lists);
        self.verifies = self.verifies.saturating_add(other.verifies);
        self.deletes = self.deletes.saturating_add(other.deletes);
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Complete rolled-up usage for one UTC day (`YYYY-MM-DD`) or one aggregated window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyBucket {
    #[serde(default, skip_serializing_if = "SearchDayStats::is_empty")]
    pub search: SearchDayStats,
    #[serde(default, skip_serializing_if = "FetchDayStats::is_empty")]
    pub fetch: FetchDayStats,
    #[serde(default, skip_serializing_if = "ExtractDayStats::is_empty")]
    pub extract: ExtractDayStats,
    #[serde(default, skip_serializing_if = "CrawlDayStats::is_empty")]
    pub crawl: CrawlDayStats,
    #[serde(default, skip_serializing_if = "MapDayStats::is_empty")]
    pub map: MapDayStats,
    #[serde(default, skip_serializing_if = "EvidenceDayStats::is_empty")]
    pub evidence: EvidenceDayStats,
}

impl DailyBucket {
    pub fn is_empty(&self) -> bool {
        self.search.is_empty()
            && self.fetch.is_empty()
            && self.extract.is_empty()
            && self.crawl.is_empty()
            && self.map.is_empty()
            && self.evidence.is_empty()
    }

    pub fn apply(&mut self, event: &StatsEvent) {
        match event {
            StatsEvent::SearchQuery {
                surface,
                mode,
                ok,
                cached,
                timing_ms,
                paced_ms,
                collapsed_duplicates,
                fallback_from,
            } => {
                let q = &mut self.search.queries;
                q.total = q.total.saturating_add(1);
                if *ok {
                    q.succeeded = q.succeeded.saturating_add(1);
                } else {
                    q.failed = q.failed.saturating_add(1);
                }
                if *cached {
                    q.cached = q.cached.saturating_add(1);
                }
                match mode {
                    SearchModeKind::Auto => q.auto = q.auto.saturating_add(1),
                    SearchModeKind::Federated => q.federated = q.federated.saturating_add(1),
                    SearchModeKind::Explicit => q.explicit = q.explicit.saturating_add(1),
                }
                match surface {
                    CallerSurface::Cli => q.cli = q.cli.saturating_add(1),
                    CallerSurface::Mcp => q.mcp = q.mcp.saturating_add(1),
                }
                q.collapsed_duplicates =
                    q.collapsed_duplicates.saturating_add(*collapsed_duplicates);
                q.timing_ms = q.timing_ms.saturating_add(*timing_ms);
                q.paced_ms = q.paced_ms.saturating_add(*paced_ms);
                if !fallback_from.is_empty() {
                    q.fallback_queries = q.fallback_queries.saturating_add(1);
                    for provider in fallback_from {
                        let entry = self.search.providers.entry(provider.clone()).or_default();
                        entry.fallback_from = entry.fallback_from.saturating_add(1);
                    }
                }
            }
            StatsEvent::SearchProvider {
                provider,
                outcome,
                error_kind,
                credits,
                exa_variant,
                paced_ms,
                timing_ms,
            } => {
                let entry = self.search.providers.entry(provider.clone()).or_default();
                entry.requests = entry.requests.saturating_add(1);
                match outcome {
                    ProviderCallOutcome::Succeeded => {
                        entry.succeeded = entry.succeeded.saturating_add(1);
                        entry.credits = entry.credits.saturating_add(*credits);
                        if let Some(variant) = exa_variant {
                            match variant {
                                ExaVariant::Lite => {
                                    entry.exa_lite_requests =
                                        entry.exa_lite_requests.saturating_add(1);
                                }
                                ExaVariant::Auto => {
                                    entry.exa_auto_requests =
                                        entry.exa_auto_requests.saturating_add(1);
                                }
                            }
                        }
                    }
                    ProviderCallOutcome::Failed => {
                        entry.failed = entry.failed.saturating_add(1);
                    }
                    ProviderCallOutcome::RateLimited => {
                        entry.rate_limited = entry.rate_limited.saturating_add(1);
                    }
                    ProviderCallOutcome::QuotaExhausted => {
                        entry.quota_exhausted = entry.quota_exhausted.saturating_add(1);
                    }
                    ProviderCallOutcome::Abandoned => {
                        entry.abandoned = entry.abandoned.saturating_add(1);
                        // Abandoned federated dispatches may still be billed by the provider.
                        entry.credits = entry.credits.saturating_add(*credits);
                    }
                }
                if let Some(ref kind) = error_kind {
                    let count = entry.errors.entry(kind.clone()).or_insert(0);
                    *count = count.saturating_add(1);
                }
                entry.paced_ms = entry.paced_ms.saturating_add(*paced_ms);
                if !matches!(outcome, ProviderCallOutcome::Abandoned) {
                    entry.timing_ms = entry.timing_ms.saturating_add(*timing_ms);
                    entry.latency.record(*timing_ms);
                }
            }
            StatsEvent::Fetch {
                surface,
                ok,
                raw,
                staged,
                strategy,
                cached,
                escalated,
                outcome,
                error_kind,
                raw_bytes,
                output_bytes,
                timing_ms,
                surgical,
            } => {
                let f = &mut self.fetch;
                f.total = f.total.saturating_add(1);
                if *ok {
                    f.succeeded = f.succeeded.saturating_add(1);
                } else {
                    f.failed = f.failed.saturating_add(1);
                }
                match surface {
                    CallerSurface::Cli => f.cli = f.cli.saturating_add(1),
                    CallerSurface::Mcp => f.mcp = f.mcp.saturating_add(1),
                }
                if *raw {
                    f.raw = f.raw.saturating_add(1);
                }
                if *staged {
                    f.staged = f.staged.saturating_add(1);
                }
                if *cached {
                    f.cache_hits = f.cache_hits.saturating_add(1);
                    f.cache_hit_bytes = f.cache_hit_bytes.saturating_add(*raw_bytes);
                }
                if *escalated {
                    f.escalated = f.escalated.saturating_add(1);
                    if *ok {
                        f.escalated_succeeded = f.escalated_succeeded.saturating_add(1);
                    }
                }
                f.raw_bytes = f.raw_bytes.saturating_add(*raw_bytes);
                f.output_bytes = f.output_bytes.saturating_add(*output_bytes);
                f.timing_ms = f.timing_ms.saturating_add(*timing_ms);
                f.surgical.record(*surgical);

                if let Some(ref strat) = strategy {
                    let entry = f.strategies.entry(strat.clone()).or_default();
                    entry.count = entry.count.saturating_add(1);
                    if !*ok {
                        entry.failed = entry.failed.saturating_add(1);
                    }
                    entry.timing_ms = entry.timing_ms.saturating_add(*timing_ms);
                }
                if let Some(out) = outcome {
                    match out {
                        FetchOutcomeKind::Complete => {
                            f.outcomes.complete = f.outcomes.complete.saturating_add(1);
                        }
                        FetchOutcomeKind::IncompleteShell => {
                            f.outcomes.incomplete_shell =
                                f.outcomes.incomplete_shell.saturating_add(1);
                        }
                        FetchOutcomeKind::ImageOnlyDocument => {
                            f.outcomes.image_only_document =
                                f.outcomes.image_only_document.saturating_add(1);
                        }
                    }
                }
                if let Some(ref err) = error_kind {
                    let count = f.errors.entry(err.clone()).or_insert(0);
                    *count = count.saturating_add(1);
                }
                if *ok {
                    if *cached {
                        f.latency_by_tier.cache.record(*timing_ms);
                    } else if matches!(strategy.as_deref(), Some("cef" | "cdp" | "cdp_attach")) {
                        f.latency_by_tier.browser.record(*timing_ms);
                    } else {
                        f.latency_by_tier.network.record(*timing_ms);
                    }
                }
            }
            StatsEvent::Extract {
                surface,
                ok,
                pdf,
                error_kind,
                raw_bytes,
                output_bytes,
                timing_ms,
            } => {
                let e = &mut self.extract;
                e.total = e.total.saturating_add(1);
                if *ok {
                    e.succeeded = e.succeeded.saturating_add(1);
                } else {
                    e.failed = e.failed.saturating_add(1);
                }
                match surface {
                    CallerSurface::Cli => e.cli = e.cli.saturating_add(1),
                    CallerSurface::Mcp => e.mcp = e.mcp.saturating_add(1),
                }
                if *pdf {
                    e.pdf = e.pdf.saturating_add(1);
                }
                if let Some(ref kind) = error_kind {
                    let count = e.errors.entry(kind.clone()).or_insert(0);
                    *count = count.saturating_add(1);
                }
                e.raw_bytes = e.raw_bytes.saturating_add(*raw_bytes);
                e.output_bytes = e.output_bytes.saturating_add(*output_bytes);
                e.timing_ms = e.timing_ms.saturating_add(*timing_ms);
            }
            StatsEvent::Crawl {
                surface,
                ok,
                pages_crawled,
                pages_failed,
                urls_discovered,
                sitemaps_fetched,
                output_bytes,
                timing_ms,
            } => {
                let c = &mut self.crawl;
                c.runs = c.runs.saturating_add(1);
                if *ok {
                    c.succeeded = c.succeeded.saturating_add(1);
                } else {
                    c.failed = c.failed.saturating_add(1);
                }
                match surface {
                    CallerSurface::Cli => c.cli = c.cli.saturating_add(1),
                    CallerSurface::Mcp => c.mcp = c.mcp.saturating_add(1),
                }
                c.pages_crawled = c.pages_crawled.saturating_add(*pages_crawled);
                c.pages_failed = c.pages_failed.saturating_add(*pages_failed);
                c.urls_discovered = c.urls_discovered.saturating_add(*urls_discovered);
                c.sitemaps_fetched = c.sitemaps_fetched.saturating_add(*sitemaps_fetched);
                c.output_bytes = c.output_bytes.saturating_add(*output_bytes);
                c.timing_ms = c.timing_ms.saturating_add(*timing_ms);
            }
            StatsEvent::Map {
                surface,
                ok,
                urls_found,
                from_sitemap,
                pages_attempted,
                timing_ms,
            } => {
                let m = &mut self.map;
                m.runs = m.runs.saturating_add(1);
                if *ok {
                    m.succeeded = m.succeeded.saturating_add(1);
                } else {
                    m.failed = m.failed.saturating_add(1);
                }
                match surface {
                    CallerSurface::Cli => m.cli = m.cli.saturating_add(1),
                    CallerSurface::Mcp => m.mcp = m.mcp.saturating_add(1),
                }
                m.urls_found = m.urls_found.saturating_add(*urls_found);
                m.from_sitemap = m.from_sitemap.saturating_add(*from_sitemap);
                m.pages_attempted = m.pages_attempted.saturating_add(*pages_attempted);
                m.timing_ms = m.timing_ms.saturating_add(*timing_ms);
            }
            StatsEvent::Evidence { surface, op, ok } => {
                let ev = &mut self.evidence;
                ev.total = ev.total.saturating_add(1);
                if !*ok {
                    ev.failed = ev.failed.saturating_add(1);
                }
                match surface {
                    CallerSurface::Cli => ev.cli = ev.cli.saturating_add(1),
                    CallerSurface::Mcp => ev.mcp = ev.mcp.saturating_add(1),
                }
                match op {
                    EvidenceOpKind::Init => ev.inits = ev.inits.saturating_add(1),
                    EvidenceOpKind::Capture => ev.captures = ev.captures.saturating_add(1),
                    EvidenceOpKind::Import => ev.imports = ev.imports.saturating_add(1),
                    EvidenceOpKind::Outline => ev.outlines = ev.outlines.saturating_add(1),
                    EvidenceOpKind::Read => ev.reads = ev.reads.saturating_add(1),
                    EvidenceOpKind::Search => ev.searches = ev.searches.saturating_add(1),
                    EvidenceOpKind::Diff => ev.diffs = ev.diffs.saturating_add(1),
                    EvidenceOpKind::List => ev.lists = ev.lists.saturating_add(1),
                    EvidenceOpKind::Verify => ev.verifies = ev.verifies.saturating_add(1),
                    EvidenceOpKind::Delete => ev.deletes = ev.deletes.saturating_add(1),
                }
            }
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.search.merge(&other.search);
        self.fetch.merge(&other.fetch);
        self.extract.merge(&other.extract);
        self.crawl.merge(&other.crawl);
        self.map.merge(&other.map);
        self.evidence.merge(&other.evidence);
    }
}
