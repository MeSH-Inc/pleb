//! MCP input shapes shared by the schema catalog and the call planner.
//! Deserialization records the caller's fields. Only the planner validates
//! a combination of fields or authorizes a concrete tool invocation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::MAX_MCP_BATCH_URLS;
use crate::arguments::evidence::{CollectionByteLimit, EvidenceSearchLimit};
use crate::arguments::extract::ExtractArguments;
use crate::arguments::fetch::{BatchItemArguments, FetchArguments};
use crate::arguments::search::SearchArguments;
use crate::arguments::traversal::{CrawlArguments, MapArguments};
use crate::arguments::{ByteCount, ByteOffset, HttpUrl, NonblankString, Sha256Digest};
use crate::evidence::diff::DiffReference;
use crate::evidence::{CitationHandle, CollectionName, SnapshotId};

/// Fetch URLs. Use focus, find, or outline then sections.
///
/// Pass exactly one of `url`, `urls` or `requests`; `url` may be omitted with `no_navigate`.
#[derive(JsonSchema)]
pub struct FetchToolArguments {
    #[schemars(flatten)]
    pub target: FetchTargetArguments,
    #[schemars(flatten)]
    pub fetch: FetchArguments,
}

/// Read local documents, tables, feeds or data.
///
/// Pass exactly one of `content` or `artifact_path`.
#[derive(JsonSchema)]
pub struct ExtractToolArguments {
    #[schemars(flatten)]
    pub input: ExtractInputArguments,
    #[schemars(flatten)]
    pub extract: ExtractArguments,
}

/// Web search. Use read_bytes or outline to read top public hits.
#[derive(JsonSchema)]
pub struct SearchToolArguments {
    #[schemars(flatten)]
    pub search: SearchArguments,
}

/// Crawl same-origin pages from a seed URL.
#[derive(JsonSchema)]
pub struct CrawlToolArguments {
    #[schemars(flatten)]
    pub crawl: CrawlArguments,
}

/// Discover same-origin URLs via sitemaps and links.
#[derive(JsonSchema)]
pub struct MapToolArguments {
    #[schemars(flatten)]
    pub map: MapArguments,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceActionKind {
    Capture,
    Outline,
    Read,
    Search,
    Diff,
    List,
    Delete,
}

/// Snapshots listed by pleb_status.
///
/// Collections grant MCP read or write access. Capture acquires a fresh public
/// representation, while all other actions operate on local snapshots.
#[derive(Deserialize, JsonSchema)]
pub struct EvidenceToolArguments {
    /// Action.
    pub(super) action: EvidenceActionKind,
    /// Exposed name.
    pub(super) collection: Option<CollectionName>,
    /// URL.
    pub(super) url: Option<HttpUrl>,
    /// SHA-256.
    ///
    /// SHA-256 of the acquired source bytes for capture.
    pub(super) expected_sha256: Option<Sha256Digest>,
    /// Quota.
    ///
    /// Verify the existing collection byte limit.
    pub(super) max_collection_bytes: Option<CollectionByteLimit>,
    /// cite:col/id#locator[@start..end]
    pub(super) citation: Option<CitationHandle>,
    /// For #doc, tables or T:R.
    pub(super) structure: Option<crate::extract::structure_view::StructureSelection>,
    /// Query.
    pub(super) query: Option<NonblankString>,
    /// Limit.
    ///
    /// Maximum matching passages or outline units (default 8).
    #[serde(default)]
    pub(super) limit: EvidenceSearchLimit,
    /// cite: or col/id.
    ///
    /// Left diff operand; both operands must be citations or both must be collection/snapshot IDs.
    pub(super) left: Option<DiffReference>,
    /// Like left.
    ///
    /// Right diff operand; both operands must be citations or both must be collection/snapshot IDs.
    pub(super) right: Option<DiffReference>,
    /// Snapshot.
    ///
    /// Snapshot ID (`ev_<16-hex>`).
    pub(super) snapshot_id: Option<SnapshotId>,
    /// Offset.
    ///
    /// Start byte offset within the cited passage or unit offset for outline.
    #[serde(default)]
    pub(super) offset: ByteOffset,
    /// Cap.
    ///
    /// Maximum bytes for the passage, each search snippet, or the combined line diff.
    pub(super) max_bytes: Option<ByteCount>,
    /// Verify.
    ///
    /// Also verify the original acquired source blob against `acquired_sha256`.
    #[serde(default)]
    pub(super) verify_blob: bool,
    /// Re-extract.
    ///
    /// Project both verified raw blobs again using the current extractor without mutating disk.
    #[serde(default)]
    pub(super) reextract: bool,
}

/// Target parameters of MCP `pleb_fetch`; exactly one is given unless `no_navigate` is set.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(default)]
pub struct FetchTargetArguments {
    /// HTTP(S) URL.
    pub url: Option<HttpUrl>,
    /// Public URL batch.
    #[schemars(length(min = 1, max = MAX_MCP_BATCH_URLS))]
    pub urls: Vec<HttpUrl>,
    /// Per-URL public batch.
    #[schemars(with = "Vec<BatchItemArguments>", length(min = 1, max = MAX_MCP_BATCH_URLS))]
    pub requests: Vec<Value>,
}

/// Input parameters of MCP `pleb_extract`; exactly one is given.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(default)]
pub struct ExtractInputArguments {
    /// Inline text, at most 1.5 MiB.
    pub content: Option<String>,
    /// Staged file.
    pub artifact_path: Option<NonblankString>,
}
