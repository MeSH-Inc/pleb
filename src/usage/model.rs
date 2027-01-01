//! Data model for the local usage ledger (`docs/54`).
//!
//! Stores strictly bounded, non-PII aggregate counters per UTC day (`YYYY-MM-DD`).
//! Never stores URLs, hostnames, search queries, credentials, or error messages.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::fs_private::is_zero_u64 as is_zero;
use crate::surface::CallerSurface;

#[inline]
fn inc(slot: &mut u64, delta: u64) {
    *slot = slot.saturating_add(delta);
}

#[inline]
fn record_ok(ok_slot: &mut u64, fail_slot: &mut u64, ok: bool) {
    inc(if ok { ok_slot } else { fail_slot }, 1);
}

#[inline]
fn record_surface(cli: &mut u64, mcp: &mut u64, surface: CallerSurface) {
    match surface {
        CallerSurface::Cli => inc(cli, 1),
        CallerSurface::Mcp => inc(mcp, 1),
    }
}

#[inline]
fn bump_opt_map(map: &mut BTreeMap<String, u64>, key: &Option<String>) {
    if let Some(k) = key {
        inc(map.entry(k.clone()).or_insert(0), 1);
    }
}

macro_rules! merge_fields {
    ($self:ident, $other:ident; $($field:ident),+ $(,)?) => {
        $(inc(&mut $self.$field, $other.$field);)+
    };
}

macro_rules! merge_map_counts {
    ($dst:expr, $src:expr) => {
        for (k, v) in $src {
            inc($dst.entry(k.clone()).or_insert(0), *v);
        }
    };
}

pub(crate) const LEDGER_SCHEMA_VERSION: u32 = 1;
pub(crate) const STATS_CONFIG_SCHEMA_VERSION: u32 = 1;
pub(crate) const MAX_APPLIED_JOURNAL_BATCHES: usize = 64;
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
        let slot = if timing_ms < 250 {
            &mut self.lt_250ms
        } else if timing_ms < 1_000 {
            &mut self.ms_250_1000
        } else if timing_ms < 3_000 {
            &mut self.s_1_3
        } else {
            &mut self.gt_3s
        };
        inc(slot, 1);
    }

    pub fn merge(&mut self, other: &Self) {
        merge_fields!(self, other; lt_250ms, ms_250_1000, s_1_3, gt_3s);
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
    Recover,
}

/// Surgical read flags used on a fetch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(tag = "k", rename_all = "snake_case", deny_unknown_fields)]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reported_cost_micro_usd: Option<u64>,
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
#[serde(deny_unknown_fields)]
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_journal_batches: Vec<String>,
}

impl MonthlyLedger {
    pub fn new(month: String) -> Self {
        Self {
            schema_version: LEDGER_SCHEMA_VERSION,
            month,
            days: BTreeMap::new(),
            applied_journal_batches: Vec::new(),
        }
    }

    pub(crate) fn has_applied_batch(&self, batch_id: &str) -> bool {
        self.applied_journal_batches.iter().any(|id| id == batch_id)
    }

    pub(crate) fn record_applied_batch(&mut self, batch_id: String) {
        if self.has_applied_batch(&batch_id) {
            return;
        }
        self.applied_journal_batches.push(batch_id);
        if self.applied_journal_batches.len() > MAX_APPLIED_JOURNAL_BATCHES {
            let excess = self.applied_journal_batches.len() - MAX_APPLIED_JOURNAL_BATCHES;
            self.applied_journal_batches.drain(..excess);
        }
    }
}

macro_rules! u64_stats_struct {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            req: [$($req:ident),* $(,)?],
            opt: [$($opt:ident),* $(,)?],
            $(extra: [$( $(#[$eattr:meta])* $efield:ident : $ety:ty ),* $(,)?],)?
            $(empty_field: $empty:ident $(,)?)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub struct $name {
            $(#[serde(default)] pub $req: u64,)*
            $(#[serde(default, skip_serializing_if = "is_zero")] pub $opt: u64,)*
            $($( $(#[$eattr])* pub $efield: $ety, )*)?
        }

        impl $name {
            fn merge_counters(&mut self, other: &Self) {
                merge_fields!(self, other; $($req,)* $($opt,)*);
            }
            $(
                pub fn is_empty(&self) -> bool {
                    self.$empty == 0
                }
            )?
        }
    };
}

u64_stats_struct! {
    /// Search query aggregates for a day or merged window.
    pub struct SearchQueryStats {
        req: [total, succeeded, failed],
        opt: [auto, federated, explicit, cli, mcp, collapsed_duplicates, fallback_queries, cached, timing_ms, paced_ms],
        empty_field: total,
    }
}

impl SearchQueryStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
    }
}

u64_stats_struct! {
    /// Per-provider search stats for a day or merged window.
    pub struct ProviderDayStats {
        req: [requests, succeeded, failed],
        opt: [rate_limited, quota_exhausted, abandoned],
        extra: [
            #[serde(default)] credits: u64,
            #[serde(default, skip_serializing_if = "is_zero")] exa_lite_requests: u64,
            #[serde(default, skip_serializing_if = "is_zero")] exa_auto_requests: u64,
            #[serde(default, skip_serializing_if = "is_zero")] reported_cost_micro_usd: u64,
            #[serde(default, skip_serializing_if = "is_zero")] reported_cost_requests: u64,
            #[serde(default, skip_serializing_if = "is_zero")] fallback_from: u64,
            #[serde(default, skip_serializing_if = "is_zero")] paced_ms: u64,
            #[serde(default, skip_serializing_if = "is_zero")] timing_ms: u64,
            #[serde(default, skip_serializing_if = "LatencyBuckets::is_empty")] latency: LatencyBuckets,
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] errors: BTreeMap<String, u64>,
        ],
    }
}

impl ProviderDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
        merge_fields!(self, other; credits, exa_lite_requests, exa_auto_requests, reported_cost_micro_usd, reported_cost_requests, fallback_from, paced_ms, timing_ms);
        self.latency.merge(&other.latency);
        merge_map_counts!(self.errors, &other.errors);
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

u64_stats_struct! {
    /// Per-strategy fetch counts and total timing.
    pub struct StrategyStats {
        req: [],
        opt: [count, failed, timing_ms],
    }
}

impl StrategyStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
    }
}

u64_stats_struct! {
    /// Fetch completeness outcomes.
    pub struct FetchOutcomeCounts {
        req: [],
        opt: [complete, incomplete_shell, image_only_document],
    }
}

impl FetchOutcomeCounts {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
    }

    pub fn is_empty(&self) -> bool {
        self.complete == 0 && self.incomplete_shell == 0 && self.image_only_document == 0
    }
}

u64_stats_struct! {
    /// Surgical read usage counts.
    pub struct SurgicalCounts {
        req: [],
        opt: [total, focus, sections, find, outline, offset],
        empty_field: total,
    }
}

impl SurgicalCounts {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
    }

    pub fn record(&mut self, flags: SurgicalFlags) {
        if !flags.any() {
            return;
        }
        inc(&mut self.total, 1);
        for (flag, slot) in [
            (flags.focus, &mut self.focus),
            (flags.sections, &mut self.sections),
            (flags.find, &mut self.find),
            (flags.outline, &mut self.outline),
            (flags.offset, &mut self.offset),
        ] {
            inc(slot, u64::from(flag));
        }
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

u64_stats_struct! {
    /// Fetch stats for a day or merged window.
    pub struct FetchDayStats {
        req: [total, succeeded, failed, cache_hits, escalated, raw_bytes, output_bytes],
        opt: [cli, mcp, raw, staged, cache_hit_bytes, escalated_succeeded, timing_ms],
        extra: [
            #[serde(default, skip_serializing_if = "SurgicalCounts::is_empty")] surgical: SurgicalCounts,
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] strategies: BTreeMap<String, StrategyStats>,
            #[serde(default, skip_serializing_if = "FetchOutcomeCounts::is_empty")] outcomes: FetchOutcomeCounts,
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] errors: BTreeMap<String, u64>,
            #[serde(default, skip_serializing_if = "FetchTierLatency::is_empty")] latency_by_tier: FetchTierLatency,
        ],
        empty_field: total,
    }
}

impl FetchDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
        self.surgical.merge(&other.surgical);
        for (name, st) in &other.strategies {
            self.strategies.entry(name.clone()).or_default().merge(st);
        }
        self.outcomes.merge(&other.outcomes);
        merge_map_counts!(self.errors, &other.errors);
        self.latency_by_tier.merge(&other.latency_by_tier);
    }
}

u64_stats_struct! {
    /// Offline extraction stats.
    pub struct ExtractDayStats {
        req: [],
        opt: [total, succeeded, failed, cli, mcp, pdf, raw_bytes, output_bytes, timing_ms],
        extra: [
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] errors: BTreeMap<String, u64>,
        ],
        empty_field: total,
    }
}

impl ExtractDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
        merge_map_counts!(self.errors, &other.errors);
    }
}

u64_stats_struct! {
    /// Crawl stats.
    pub struct CrawlDayStats {
        req: [],
        opt: [runs, succeeded, failed, cli, mcp, pages_crawled, pages_failed, urls_discovered, sitemaps_fetched, output_bytes, timing_ms],
        empty_field: runs,
    }
}

impl CrawlDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
    }
}

u64_stats_struct! {
    /// Map stats.
    pub struct MapDayStats {
        req: [],
        opt: [runs, succeeded, failed, cli, mcp, urls_found, from_sitemap, pages_attempted, timing_ms],
        empty_field: runs,
    }
}

impl MapDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
    }
}

u64_stats_struct! {
    /// Evidence operation stats.
    pub struct EvidenceDayStats {
        req: [],
        opt: [total, failed, cli, mcp, inits, captures, imports, outlines, reads, searches, diffs, lists, verifies, deletes, recoveries],
        empty_field: total,
    }
}

impl EvidenceDayStats {
    pub fn merge(&mut self, other: &Self) {
        self.merge_counters(other);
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
                inc(&mut q.total, 1);
                record_ok(&mut q.succeeded, &mut q.failed, *ok);
                inc(&mut q.cached, u64::from(*cached));
                inc(
                    match mode {
                        SearchModeKind::Auto => &mut q.auto,
                        SearchModeKind::Federated => &mut q.federated,
                        SearchModeKind::Explicit => &mut q.explicit,
                    },
                    1,
                );
                record_surface(&mut q.cli, &mut q.mcp, *surface);
                inc(&mut q.collapsed_duplicates, *collapsed_duplicates);
                inc(&mut q.timing_ms, *timing_ms);
                inc(&mut q.paced_ms, *paced_ms);
                if !fallback_from.is_empty() {
                    inc(&mut q.fallback_queries, 1);
                    for provider in fallback_from {
                        inc(
                            &mut self
                                .search
                                .providers
                                .entry(provider.clone())
                                .or_default()
                                .fallback_from,
                            1,
                        );
                    }
                }
            }
            StatsEvent::SearchProvider {
                provider,
                outcome,
                error_kind,
                credits,
                exa_variant,
                reported_cost_micro_usd,
                paced_ms,
                timing_ms,
            } => {
                let entry = self.search.providers.entry(provider.clone()).or_default();
                inc(&mut entry.requests, 1);
                match outcome {
                    ProviderCallOutcome::Succeeded => {
                        inc(&mut entry.succeeded, 1);
                        inc(&mut entry.credits, *credits);
                        if let Some(variant) = exa_variant {
                            inc(
                                match variant {
                                    ExaVariant::Lite => &mut entry.exa_lite_requests,
                                    ExaVariant::Auto => &mut entry.exa_auto_requests,
                                },
                                1,
                            );
                        }
                        if let Some(micro_usd) = reported_cost_micro_usd {
                            inc(&mut entry.reported_cost_micro_usd, *micro_usd);
                            inc(&mut entry.reported_cost_requests, 1);
                        }
                    }
                    ProviderCallOutcome::Failed => inc(&mut entry.failed, 1),
                    ProviderCallOutcome::RateLimited => inc(&mut entry.rate_limited, 1),
                    ProviderCallOutcome::QuotaExhausted => inc(&mut entry.quota_exhausted, 1),
                    ProviderCallOutcome::Abandoned => {
                        inc(&mut entry.abandoned, 1);
                        // Abandoned federated dispatches may still be billed by the provider.
                        inc(&mut entry.credits, *credits);
                    }
                }
                bump_opt_map(&mut entry.errors, error_kind);
                inc(&mut entry.paced_ms, *paced_ms);
                if !matches!(outcome, ProviderCallOutcome::Abandoned) {
                    inc(&mut entry.timing_ms, *timing_ms);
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
                inc(&mut f.total, 1);
                record_ok(&mut f.succeeded, &mut f.failed, *ok);
                record_surface(&mut f.cli, &mut f.mcp, *surface);
                inc(&mut f.raw, u64::from(*raw));
                inc(&mut f.staged, u64::from(*staged));
                if *cached {
                    inc(&mut f.cache_hits, 1);
                    inc(&mut f.cache_hit_bytes, *raw_bytes);
                }
                if *escalated {
                    inc(&mut f.escalated, 1);
                    inc(&mut f.escalated_succeeded, u64::from(*ok));
                }
                inc(&mut f.raw_bytes, *raw_bytes);
                inc(&mut f.output_bytes, *output_bytes);
                inc(&mut f.timing_ms, *timing_ms);
                f.surgical.record(*surgical);

                if let Some(ref strat) = strategy {
                    let entry = f.strategies.entry(strat.clone()).or_default();
                    inc(&mut entry.count, 1);
                    inc(&mut entry.failed, u64::from(!*ok));
                    inc(&mut entry.timing_ms, *timing_ms);
                }
                if let Some(out) = outcome {
                    inc(
                        match out {
                            FetchOutcomeKind::Complete => &mut f.outcomes.complete,
                            FetchOutcomeKind::IncompleteShell => &mut f.outcomes.incomplete_shell,
                            FetchOutcomeKind::ImageOnlyDocument => {
                                &mut f.outcomes.image_only_document
                            }
                        },
                        1,
                    );
                }
                bump_opt_map(&mut f.errors, error_kind);
                if *ok {
                    let bucket = if *cached {
                        &mut f.latency_by_tier.cache
                    } else if matches!(strategy.as_deref(), Some("cef" | "cdp" | "cdp_attach")) {
                        &mut f.latency_by_tier.browser
                    } else {
                        &mut f.latency_by_tier.network
                    };
                    bucket.record(*timing_ms);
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
                inc(&mut e.total, 1);
                record_ok(&mut e.succeeded, &mut e.failed, *ok);
                record_surface(&mut e.cli, &mut e.mcp, *surface);
                inc(&mut e.pdf, u64::from(*pdf));
                bump_opt_map(&mut e.errors, error_kind);
                inc(&mut e.raw_bytes, *raw_bytes);
                inc(&mut e.output_bytes, *output_bytes);
                inc(&mut e.timing_ms, *timing_ms);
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
                inc(&mut c.runs, 1);
                record_ok(&mut c.succeeded, &mut c.failed, *ok);
                record_surface(&mut c.cli, &mut c.mcp, *surface);
                inc(&mut c.pages_crawled, *pages_crawled);
                inc(&mut c.pages_failed, *pages_failed);
                inc(&mut c.urls_discovered, *urls_discovered);
                inc(&mut c.sitemaps_fetched, *sitemaps_fetched);
                inc(&mut c.output_bytes, *output_bytes);
                inc(&mut c.timing_ms, *timing_ms);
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
                inc(&mut m.runs, 1);
                record_ok(&mut m.succeeded, &mut m.failed, *ok);
                record_surface(&mut m.cli, &mut m.mcp, *surface);
                inc(&mut m.urls_found, *urls_found);
                inc(&mut m.from_sitemap, *from_sitemap);
                inc(&mut m.pages_attempted, *pages_attempted);
                inc(&mut m.timing_ms, *timing_ms);
            }
            StatsEvent::Evidence { surface, op, ok } => {
                let ev = &mut self.evidence;
                inc(&mut ev.total, 1);
                inc(&mut ev.failed, u64::from(!*ok));
                record_surface(&mut ev.cli, &mut ev.mcp, *surface);
                let slot = match op {
                    EvidenceOpKind::Init => &mut ev.inits,
                    EvidenceOpKind::Capture => &mut ev.captures,
                    EvidenceOpKind::Import => &mut ev.imports,
                    EvidenceOpKind::Outline => &mut ev.outlines,
                    EvidenceOpKind::Read => &mut ev.reads,
                    EvidenceOpKind::Search => &mut ev.searches,
                    EvidenceOpKind::Diff => &mut ev.diffs,
                    EvidenceOpKind::List => &mut ev.lists,
                    EvidenceOpKind::Verify => &mut ev.verifies,
                    EvidenceOpKind::Delete => &mut ev.deletes,
                    EvidenceOpKind::Recover => &mut ev.recoveries,
                };
                inc(slot, 1);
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
