//! Data model, configuration, ID generation, and observation DTOs for opt-in
//! local acquisition & research receipt history (`docs/70-opt-in-research-history.md`).

use ring::rand::{SecureRandom, SystemRandom};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::surface::CallerSurface;

pub const HISTORY_SCHEMA_VERSION: u32 = 1;
pub const HISTORY_CONFIG_SCHEMA_VERSION: u32 = 1;
pub const HISTORY_META_SCHEMA_VERSION: u32 = 1;

pub const DEFAULT_RETENTION_DAYS: u32 = 90;
pub const MIN_RETENTION_DAYS: u32 = 1;
pub const MAX_RETENTION_DAYS: u32 = 3_650;

pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
pub const MIN_MAX_TOTAL_BYTES: u64 = 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

pub const METADATA_LINE_MAX_BYTES: usize = 8 * 1024;
pub const RICH_LINE_MAX_BYTES: usize = 24 * 1024;
pub const SEGMENT_ROTATE_BYTES: u64 = 3 * 1024 * 1024;
pub const LOW_WATER_NUMERATOR: u64 = 85;
pub const LOW_WATER_DENOMINATOR: u64 = 100;

pub const DEFAULT_LIST_LIMIT: usize = 25;
pub const MAX_QUERY_LIMIT: usize = 500;
pub const MAX_HISTORY_TAG_BYTES: usize = 48;

pub const HISTORY_ENV: &str = "PLEB_HISTORY";
pub const HISTORY_TAG_ENV: &str = "PLEB_HISTORY_TAG";

/// Recording verbosity preset for `<state_dir>/history/`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HistoryMode {
    /// Disabled (default): never create or mutate `<state_dir>/history/`.
    #[default]
    Off,
    /// Structured acquisition receipts, redacted URLs, digests, queries, and ranked search titles.
    Metadata,
    /// Everything in `metadata` plus bounded search snippets, pre-slice headings, and find summaries.
    Rich,
}

impl HistoryMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Metadata => "metadata",
            Self::Rich => "rich",
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub const fn line_cap_bytes(self) -> usize {
        match self {
            Self::Off | Self::Metadata => METADATA_LINE_MAX_BYTES,
            Self::Rich => RICH_LINE_MAX_BYTES,
        }
    }

    /// Strict parser for `PLEB_HISTORY`: returns `None` on unrecognized values so callers fail closed.
    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" => Some(Self::Off),
            "metadata" | "meta" | "on" | "1" | "true" | "yes" => Some(Self::Metadata),
            "rich" => Some(Self::Rich),
            _ => None,
        }
    }
}

/// Provenance of the effective history mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HistoryConfigSource {
    Default,
    Config,
    Env,
    /// Corrupt/unsupported config or invalid env value forced fail-closed `off`.
    FailClosed,
}

impl HistoryConfigSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Config => "config",
            Self::Env => "env",
            Self::FailClosed => "fail_closed",
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}

fn default_max_total_bytes() -> u64 {
    DEFAULT_MAX_TOTAL_BYTES
}

/// Persisted configuration stored at `<state_dir>/history/config.json` (`0o600`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub mode: HistoryMode,
    /// Independently controls recording user-authored research text (`query`, `focus`, `find`, `sections`).
    #[serde(default = "default_true")]
    pub record_queries: bool,
    /// Independently controls recording downloaded web excerpts (search snippets and page headings).
    /// Defaults to `false` in `metadata` mode and `true` in `rich` mode unless explicitly overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_excerpts: Option<bool>,
    /// Allow recording loopback/private-host HTTP(S) requests (never relaxes auth/passive-CDP/scheme exclusions).
    #[serde(default)]
    pub include_local: bool,
    /// Rolling UTC retention horizon in days (`1..=3650`, default `90`).
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    /// Maximum aggregate segment bytes before evicting to the `0.85x` low-water mark (`1 MiB..=512 MiB`).
    #[serde(default = "default_max_total_bytes")]
    pub max_total_bytes: u64,
    /// Canonical host or `*.suffix` patterns excluded from recording across all structured URL fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_domains: Vec<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extensions: crate::json_fields::Extensions,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            schema_version: HISTORY_CONFIG_SCHEMA_VERSION,
            mode: HistoryMode::Off,
            record_queries: true,
            record_excerpts: None,
            include_local: false,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            exclude_domains: Vec::new(),
            extensions: Default::default(),
        }
    }
}

impl HistoryConfig {
    pub fn effective_record_excerpts(&self, mode: HistoryMode) -> bool {
        match mode {
            HistoryMode::Off => false,
            HistoryMode::Metadata => self.record_excerpts.unwrap_or(false),
            HistoryMode::Rich => self.record_excerpts.unwrap_or(true),
        }
    }
}

/// Non-sensitive operational health metrics for `<state_dir>/history/`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryHealth {
    pub generation: u64,
    pub dropped_records: u64,
    pub segment_count: usize,
    pub total_bytes: u64,
    pub estimated_entries: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_ts: Option<u64>,
}

/// Effective resolved configuration returned by `pleb history config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EffectiveHistoryConfig {
    pub mode: HistoryMode,
    pub source: HistoryConfigSource,
    pub persisted_mode: HistoryMode,
    pub record_queries: bool,
    pub record_excerpts: bool,
    pub include_local: bool,
    pub retention_days: u32,
    pub max_total_bytes: u64,
    pub exclude_domains: Vec<String>,
    pub config_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub health: HistoryHealth,
}

/// Storage footprint reported to `pleb stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryStorageFootprint {
    pub bytes: u64,
    pub segment_files: usize,
}

/// Top-level operation category recorded in history.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOp {
    Fetch,
    Search,
    Crawl,
    Map,
    Evidence,
}

impl HistoryOp {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Search => "search",
            Self::Crawl => "crawl",
            Self::Map => "map",
            Self::Evidence => "evidence",
        }
    }
}

/// Underlying acquisition source observed for a fetch/evidence receipt. `daemon_buffer` means reused from memory: from
/// the daemon's buffer, from the session's own, or from the same read by another caller at the same time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcquisitionSource {
    #[default]
    Network,
    PageCache,
    Revalidated,
    // Stored records keep the name from when only the daemon had a buffer.
    #[serde(rename = "daemon_buffer")]
    Memory,
}

/// Honest delivery outcome observed at the logical operation boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    #[default]
    Returned,
    Omitted,
    Failed,
    Canceled,
}

/// Custody level admitted for one receipt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CustodyLevel {
    /// Clean anonymous non-local acquisition; full configured receipt persisted.
    #[default]
    Full,
    /// Cookie-reused (`transport_used_cookies`) or navigated CDP; degraded to origin + outcome only.
    OriginOnly,
}

/// Honest change classification between consecutive observations of the same URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Initial,
    CacheReplay,
    Unchanged,
    SourceBytesOnly,
    ProjectedTextChanged,
    RepresentationChanged,
    NotComparable,
}

impl TransitionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::CacheReplay => "cache_replay",
            Self::Unchanged => "unchanged",
            Self::SourceBytesOnly => "source_bytes_only",
            Self::ProjectedTextChanged => "projected_text_changed",
            Self::RepresentationChanged => "representation_changed",
            Self::NotComparable => "not_comparable",
        }
    }
}

/// Persisted segment inventory entry inside `<state_dir>/history/meta.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub name: String,
    pub min_ts_ms: u64,
    pub max_ts_ms: u64,
    pub bytes: u64,
    pub entries: u64,
    #[serde(flatten)]
    pub extensions: crate::json_fields::Extensions,
}

/// Store metadata persisted at `<state_dir>/history/meta.json` (`0o600`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMeta {
    pub schema_version: u32,
    pub generation: u64,
    #[serde(default)]
    pub dropped_records: u64,
    #[serde(default)]
    pub next_seq: u64,
    #[serde(default)]
    pub segments: Vec<SegmentMeta>,
    #[serde(flatten)]
    pub extensions: crate::json_fields::Extensions,
}

impl Default for HistoryMeta {
    fn default() -> Self {
        Self {
            schema_version: HISTORY_META_SCHEMA_VERSION,
            generation: 1,
            dropped_records: 0,
            next_seq: 1,
            segments: Vec::new(),
            extensions: Default::default(),
        }
    }
}

/// Link to a durable `pleb evidence` snapshot captured alongside or directly via `evidence capture`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceLinkReceipt {
    pub collection: String,
    pub snapshot_id: String,
    pub citation: String,
}

/// Surgical read parameters recorded on a fetch receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SurgicalReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub find: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

impl SurgicalReceipt {
    pub fn is_empty(&self) -> bool {
        self.focus.is_none()
            && self.find.is_empty()
            && self.sections.is_empty()
            && !self.outline
            && self.offset.is_none()
    }
}

/// Compact per-phrase `find` provenance summary (preserving checked scope & cautions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindQuerySummary {
    pub query: String,
    pub total_matches: usize,
    pub certified_absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caution: Option<String>,
}

/// Fetch-specific receipt payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FetchReceipt {
    pub request_url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_query_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub final_query_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub representation_query_redacted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub url_truncated: bool,
    /// Locally keyed HMAC-SHA256 hex digest of the canonical unredacted final (or request) URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_hmac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(default)]
    pub acquisition_source: AcquisitionSource,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verified_public_egress: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub escalated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub staged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_text_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extractor_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub raw_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub output_bytes: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "SurgicalReceipt::is_empty")]
    pub surgical: SurgicalReceipt,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headings: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_headings: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub headings_partial: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub find_summary: Vec<FindQuerySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find_checked_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceLinkReceipt>,
}

/// One provider dispatch attempt recorded inside a search receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchAttemptRecord {
    pub provider: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub estimated_credits: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exa_variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub paced_ms: u64,
}

/// One returned result inside a search receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchResultReceipt {
    pub rank: usize,
    pub url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub query_redacted: bool,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub extra_snippet_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternate_urls: Vec<String>,
}

/// Search filters recorded on a search receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchFiltersReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub limit: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_results: bool,
}

/// Search-specific receipt payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub requested_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers_used: Vec<String>,
    #[serde(default)]
    pub filters: SearchFiltersReceipt,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub estimated_credits: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<SearchAttemptRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_from: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub total_results: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_results: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_snippets: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub collapsed_duplicates: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<SearchResultReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// One crawled page summary inside a crawl receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlPageReceipt {
    pub url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub query_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_sha256: Option<String>,
}

/// Crawl-specific receipt payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlReceipt {
    pub seed_url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed_query_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_final_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    pub depth: usize,
    pub max_pages: usize,
    pub pages_attempted: usize,
    pub pages_succeeded: usize,
    pub pages_failed: usize,
    pub urls_discovered: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub output_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<CrawlPageReceipt>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_pages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// Map-specific receipt payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MapReceipt {
    pub seed_url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed_query_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_final_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    pub from_sitemap: usize,
    pub pages_attempted: usize,
    pub urls_found: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_urls: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// Direct `pleb evidence capture` pointer receipt payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceReceipt {
    pub request_url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_query_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub final_query_redacted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub url_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_hmac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceLinkReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// Discriminated per-operation receipt payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HistoryPayload {
    Fetch(Box<FetchReceipt>),
    Search(SearchReceipt),
    Crawl(CrawlReceipt),
    Map(MapReceipt),
    Evidence(EvidenceReceipt),
}

impl HistoryPayload {
    pub const fn op(&self) -> HistoryOp {
        match self {
            Self::Fetch(_) => HistoryOp::Fetch,
            Self::Search(_) => HistoryOp::Search,
            Self::Crawl(_) => HistoryOp::Crawl,
            Self::Map(_) => HistoryOp::Map,
            Self::Evidence(_) => HistoryOp::Evidence,
        }
    }
}

/// One self-contained JSONL record in `<state_dir>/history/segments/*.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryRecord {
    pub v: u32,
    pub id: String,
    pub ts_ms: u64,
    pub ts: u64,
    pub surface: CallerSurface,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub op: HistoryOp,
    pub ok: bool,
    #[serde(default)]
    pub delivery: DeliveryStatus,
    #[serde(default)]
    pub custody: CustodyLevel,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_index: Option<usize>,
    /// Marks records containing remote-derived untrusted text (titles, headings, snippets).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untrusted_content: bool,
    #[serde(flatten)]
    pub payload: HistoryPayload,
}

impl HistoryRecord {
    /// A receipt's ID, wall time and operation must agree with the fields
    /// used to index and retrieve it. Never act on an inconsistent receipt.
    pub(crate) fn is_consistent(&self) -> bool {
        self.v == HISTORY_SCHEMA_VERSION
            && self.ts_ms / 1_000 == self.ts
            && parse_history_id_ts_ms(&self.id) == Some(self.ts_ms)
            && self.payload.op() == self.op
    }
}

/// Custody signals observed at acquisition time before per-hop evidence is discarded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcquisitionCustody {
    pub verified_public_egress: bool,
    pub acquisition_source: AcquisitionSource,
    pub transport_used_cookies: bool,
    pub is_passive_cdp: bool,
    pub is_navigated_cdp: bool,
    pub redirect_urls: Vec<String>,
}

/// Typed internal observation emitted by `fetch` / `evidence` engines into `HistoryRecorder`.
#[derive(Debug, Clone, Default)]
pub struct FetchObservation {
    pub request_url: String,
    pub final_url: Option<String>,
    pub representation_url: Option<String>,
    pub ok: bool,
    pub delivery: DeliveryStatus,
    pub status_code: Option<u16>,
    pub content_type: Option<String>,
    pub strategy: Option<String>,
    pub escalated: bool,
    pub cached: bool,
    pub raw: bool,
    pub staged: bool,
    pub content_outcome: Option<String>,
    pub focus_outcome: Option<String>,
    pub focus_section: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub published_date: Option<String>,
    pub acquired_sha256: Option<String>,
    pub projected_text_sha256: Option<String>,
    pub extractor_version: Option<String>,
    pub source_mode: Option<String>,
    pub raw_bytes: u64,
    pub output_bytes: u64,
    pub truncated: bool,
    pub timing_ms: u64,
    pub surgical: SurgicalReceipt,
    pub headings: Vec<String>,
    pub headings_partial: bool,
    pub find_summary: Vec<FindQuerySummary>,
    pub find_checked_scope: Option<String>,
    pub find_complete: Option<bool>,
    pub error_kind: Option<String>,
    pub evidence: Option<EvidenceLinkReceipt>,
    pub custody: AcquisitionCustody,
    pub parent_id: Option<String>,
    pub group_id: Option<String>,
    pub batch_index: Option<usize>,
}

/// Typed internal observation emitted by `search` provider dispatch into `HistoryRecorder`.
#[derive(Debug, Clone, Default)]
pub struct SearchObservation {
    pub query: String,
    pub requested_provider: String,
    pub provider: Option<String>,
    pub providers_used: Vec<String>,
    pub filters: SearchFiltersReceipt,
    pub ok: bool,
    pub delivery: DeliveryStatus,
    pub cached: bool,
    pub timing_ms: u64,
    pub estimated_credits: u64,
    pub attempts: Vec<SearchAttemptRecord>,
    pub fallback_from: Vec<String>,
    pub total_results: usize,
    pub collapsed_duplicates: usize,
    pub results: Vec<SearchResultReceipt>,
    pub error_kind: Option<String>,
    pub explicit_id: Option<String>,
}

/// Typed internal observation emitted by `crawl` into `HistoryRecorder`.
#[derive(Debug, Clone, Default)]
pub struct CrawlObservation {
    pub seed_url: String,
    pub seed_final_origin: Option<String>,
    pub focus: Option<String>,
    pub depth: usize,
    pub max_pages: usize,
    pub pages_attempted: usize,
    pub pages_succeeded: usize,
    pub pages_failed: usize,
    pub urls_discovered: usize,
    pub output_bytes: u64,
    pub timing_ms: u64,
    pub ok: bool,
    pub delivery: DeliveryStatus,
    pub stop_reason: Option<String>,
    pub pages: Vec<CrawlPageReceipt>,
    pub alias_hosts: Vec<String>,
    pub error_kind: Option<String>,
}

/// Typed internal observation emitted by `map` into `HistoryRecorder`.
#[derive(Debug, Clone, Default)]
pub struct MapObservation {
    pub seed_url: String,
    pub seed_final_origin: Option<String>,
    pub focus: Option<String>,
    pub from_sitemap: usize,
    pub pages_attempted: usize,
    pub urls_found: usize,
    pub timing_ms: u64,
    pub ok: bool,
    pub delivery: DeliveryStatus,
    pub stop_reason: Option<String>,
    pub urls: Vec<String>,
    pub alias_hosts: Vec<String>,
    pub error_kind: Option<String>,
}

/// Typed internal observation emitted by direct `evidence capture` into `HistoryRecorder`.
#[derive(Debug, Clone, Default)]
pub struct EvidenceCaptureObservation {
    pub request_url: String,
    pub final_url: Option<String>,
    pub title: Option<String>,
    pub acquired_sha256: Option<String>,
    pub projected_sha256: Option<String>,
    pub timing_ms: u64,
    pub ok: bool,
    pub evidence: Option<EvidenceLinkReceipt>,
    pub error_kind: Option<String>,
    pub redirect_urls: Vec<String>,
}

/// Output returned by `pleb history promote <ID> <COLLECTION>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryPromoteOutput {
    pub history_id: String,
    pub target_url: String,
    pub collection: String,
    pub snapshot_id: String,
    pub citation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_acquired_sha256: Option<String>,
    pub captured_acquired_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_matched: Option<bool>,
    pub status: String,
}

/// Timeline row returned by `pleb history timeline <URL>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TimelineEntry {
    pub id: String,
    pub ts: u64,
    pub op: HistoryOp,
    pub ok: bool,
    pub transition: TransitionKind,
    pub acquisition_source: AcquisitionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_text_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceLinkReceipt>,
}

pub(crate) use crate::fs_private::{is_zero_u64, is_zero_usize};

const BASE36_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const TS_BASE36_WIDTH: usize = 11;
const ID_RAND_BYTES: usize = 12; // 96 bits -> 24 lowercase hex chars

/// Encodes `ts_ms` into a fixed-width 11-character lowercase base36 string (covers through > 4,000 CE).
pub fn encode_ts_ms_base36(mut ts_ms: u64) -> String {
    let mut buf = [b'0'; TS_BASE36_WIDTH];
    for slot in buf.iter_mut().rev() {
        let rem = (ts_ms % 36) as usize;
        *slot = BASE36_ALPHABET[rem];
        ts_ms /= 36;
    }
    String::from_utf8(buf.to_vec()).expect("ASCII base36")
}

/// Decodes an 11-character lowercase base36 millisecond timestamp.
pub fn decode_ts_ms_base36(raw: &str) -> Option<u64> {
    if raw.len() != TS_BASE36_WIDTH {
        return None;
    }
    let mut acc = 0u64;
    for byte in raw.bytes() {
        let digit = match byte {
            b'0'..=b'9' => u64::from(byte - b'0'),
            b'a'..=b'z' => u64::from(byte - b'a' + 10),
            _ => return None,
        };
        acc = acc.checked_mul(36)?.checked_add(digit)?;
    }
    Some(acc)
}

/// Generates a collision-safe, lexicographically time-ordered history receipt ID
/// (`h_<11char_base36_ts_ms>_<24hex_csprng>`).
pub fn mint_history_id(ts_ms: u64) -> String {
    let mut rand_bytes = [0u8; ID_RAND_BYTES];
    let rng = SystemRandom::new();
    if rng.fill(&mut rand_bytes).is_err() {
        // Monotonic fallback only if OS CSPRNG fails unexpectedly.
        let pid = u64::from(std::process::id()).to_be_bytes();
        rand_bytes[..8].copy_from_slice(&pid);
        rand_bytes[8..12].copy_from_slice(&(ts_ms as u32).to_be_bytes());
    }
    let ts_part = encode_ts_ms_base36(ts_ms);
    let mut out = String::with_capacity(2 + TS_BASE36_WIDTH + 1 + ID_RAND_BYTES * 2);
    out.push_str("h_");
    out.push_str(&ts_part);
    out.push('_');
    for b in rand_bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Generates a batch/group correlation ID (`g_<11char_base36_ts_ms>_<24hex_csprng>`).
pub fn mint_group_id(ts_ms: u64) -> String {
    let mut id = mint_history_id(ts_ms);
    id.replace_range(0..1, "g");
    id
}

/// Validates a history ID and extracts its embedded UTC millisecond timestamp.
pub fn parse_history_id_ts_ms(id: &str) -> Option<u64> {
    let rest = id.strip_prefix("h_")?;
    let (ts_part, rand_part) = rest.split_once('_')?;
    if rand_part.len() != ID_RAND_BYTES * 2
        || !rand_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    decode_ts_ms_base36(ts_part)
}

/// Validates and normalizes a `PLEB_HISTORY_TAG` slug (`^[a-z0-9][a-z0-9._-]{0,47}$`).
pub fn sanitize_history_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > MAX_HISTORY_TAG_BYTES {
        return None;
    }
    let mut bytes = trimmed.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return None;
    }
    Some(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_id_roundtrips_timestamp_and_sorts_lexicographically() {
        let t1 = 1_798_060_000_123u64;
        let t2 = 1_798_060_000_999u64;
        let t3 = 4_102_444_800_000u64; // year 2100
        let id1 = mint_history_id(t1);
        let id2 = mint_history_id(t2);
        let id3 = mint_history_id(t3);
        assert_eq!(parse_history_id_ts_ms(&id1), Some(t1));
        assert_eq!(parse_history_id_ts_ms(&id2), Some(t2));
        assert_eq!(parse_history_id_ts_ms(&id3), Some(t3));
        assert!(id1 < id2);
        assert!(id2 < id3);
        assert_eq!(id1.len(), 2 + 11 + 1 + 24);
    }

    #[test]
    fn mode_parser_fails_closed_on_unknown_values() {
        assert_eq!(HistoryMode::parse_strict("off"), Some(HistoryMode::Off));
        assert_eq!(
            HistoryMode::parse_strict("metadata"),
            Some(HistoryMode::Metadata)
        );
        assert_eq!(HistoryMode::parse_strict("RICH"), Some(HistoryMode::Rich));
        assert_eq!(HistoryMode::parse_strict("bogus"), None);
        assert_eq!(HistoryMode::parse_strict(""), None);
    }

    #[test]
    fn tag_validation_rejects_bad_slugs() {
        assert_eq!(
            sanitize_history_tag("  Tokio-Audit_1.2 "),
            Some("tokio-audit_1.2".to_string())
        );
        assert_eq!(sanitize_history_tag("-leading-dash"), None);
        assert_eq!(sanitize_history_tag("has space"), None);
        assert_eq!(sanitize_history_tag(&"a".repeat(49)), None);
    }

    #[test]
    fn acquisition_sources_keep_the_names_that_version_1_0_reads() {
        for (source, name) in [
            (AcquisitionSource::Network, "network"),
            (AcquisitionSource::PageCache, "page_cache"),
            (AcquisitionSource::Revalidated, "revalidated"),
            (AcquisitionSource::Memory, "daemon_buffer"),
        ] {
            assert_eq!(serde_json::to_value(source).unwrap(), name);
            let read: AcquisitionSource = serde_json::from_value(name.into()).unwrap();
            assert_eq!(read, source);
        }
    }
}
