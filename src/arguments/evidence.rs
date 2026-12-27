use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Bounded, ByteCount, ByteOffset, HttpUrl, NonblankString, Sha256Digest};
use crate::evidence::diff::DiffTarget;
use crate::evidence::ops::{DeleteTarget, ImportOptions, ImportSource};
use crate::evidence::search::{DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT};
use crate::evidence::{
    CitationHandle, CollectionName, EvidenceError, McpAccess, SnapshotId, DEFAULT_MAX_SNAPSHOTS,
    DEFAULT_MAX_TOTAL_BYTES, MAX_SNAPSHOTS, MAX_TOTAL_BYTES,
};

pub type CollectionByteLimit = Bounded<1, MAX_TOTAL_BYTES, DEFAULT_MAX_TOTAL_BYTES>;
pub type CollectionSnapshotLimit =
    Bounded<1, { MAX_SNAPSHOTS as u64 }, { DEFAULT_MAX_SNAPSHOTS as u64 }>;
pub type EvidenceSearchLimit =
    Bounded<1, { MAX_SEARCH_LIMIT as u64 }, { DEFAULT_SEARCH_LIMIT as u64 }>;

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceInitArguments {
    pub collection: CollectionName,
    /// Maximum bytes stored in the collection.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub max_bytes: CollectionByteLimit,
    /// Maximum number of snapshots.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub max_snapshots: CollectionSnapshotLimit,
    /// Collection access granted to MCP.
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub mcp_access: McpAccess,
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceCaptureArguments {
    pub collection: CollectionName,
    /// Public HTTP(S) URL to capture.
    pub url: HttpUrl,
    /// Require this SHA-256 digest of the acquired source bytes.
    #[arg(long = "expect-sha256", alias = "expected-sha256")]
    pub expected_sha256: Option<Sha256Digest>,
    /// Byte budget for a new collection, or expected budget for an existing one.
    #[arg(long)]
    pub max_collection_bytes: Option<CollectionByteLimit>,
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceImportArguments {
    pub collection: CollectionName,
    /// A regular file or '-' for stdin.
    #[arg(value_name = "PATH|-")]
    pub source: PathBuf,
    /// Optional base URL for relative links. The URL is never fetched.
    #[arg(long)]
    pub url: Option<HttpUrl>,
    /// Input MIME type.
    #[arg(long)]
    pub content_type: Option<NonblankString>,
    /// Require this SHA-256 of the local bytes before projection or storage.
    #[arg(
        long = "expect-sha256",
        alias = "expected-sha256",
        value_name = "SHA256"
    )]
    pub expected_sha256: Option<Sha256Digest>,
    /// Permit the import into a collection with MCP access.
    #[arg(long)]
    #[serde(default)]
    pub allow_mcp_exposure: bool,
    /// Byte budget for a new collection, or expected budget for an existing one.
    #[arg(long)]
    pub max_collection_bytes: Option<CollectionByteLimit>,
}

impl EvidenceImportArguments {
    pub fn into_import(self) -> (CollectionName, ImportOptions) {
        let source = if self.source.as_os_str() == "-" {
            ImportSource::Stdin
        } else {
            ImportSource::Path(self.source)
        };
        (
            self.collection,
            ImportOptions {
                source,
                url: self.url.map(|url| url.to_string()),
                content_type: self.content_type.map(NonblankString::into_string),
                expected_sha256: self.expected_sha256,
                allow_mcp_exposure: self.allow_mcp_exposure,
                max_collection_bytes: self.max_collection_bytes.map(Bounded::get),
            },
        )
    }
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceReadArguments {
    /// cite:<collection>/<id>#<locator>[@start..end]
    #[allow(rustdoc::invalid_html_tags, rustdoc::broken_intra_doc_links)]
    #[schemars(with = "CitationHandle")]
    pub citation: String,
    /// Archived tables or TABLE:ROW (1-based) for an unsliced #doc citation.
    #[arg(long, value_name = "tables|TABLE:ROW")]
    pub structure: Option<crate::extract::structure_view::StructureSelection>,
    /// Maximum bytes returned from the cited passage.
    #[arg(long)]
    pub max_bytes: Option<ByteCount>,
    /// Start byte within the cited passage.
    #[arg(long, default_value_t)]
    #[serde(default)]
    pub offset: ByteOffset,
    /// Also verify the original source bytes.
    #[arg(long)]
    #[serde(default)]
    pub verify_blob: bool,
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceSearchArguments {
    pub collection: CollectionName,
    pub query: NonblankString,
    /// Maximum number of matching passages.
    #[arg(short = 'n', long, default_value_t)]
    #[serde(default)]
    pub limit: EvidenceSearchLimit,
    /// Maximum bytes per snippet.
    #[arg(long)]
    pub max_bytes: Option<ByteCount>,
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceDiffArguments {
    /// Left citation or collection/snapshot_id reference.
    #[arg(
        requires = "right",
        required_unless_present = "collection",
        conflicts_with = "collection"
    )]
    pub left: Option<String>,
    /// Right citation or collection/snapshot_id reference.
    #[arg(requires = "left")]
    pub right: Option<String>,
    /// Collection to search for the latest two snapshots of a URL.
    #[arg(long, requires = "url")]
    pub collection: Option<CollectionName>,
    /// URL whose latest two snapshots will be compared.
    #[arg(long, requires = "collection")]
    pub url: Option<HttpUrl>,
    /// Project both verified raw blobs again using the current extractor.
    #[arg(long)]
    #[serde(default)]
    pub reextract: bool,
    /// Maximum combined bytes of line diffs.
    #[arg(long)]
    pub max_bytes: Option<ByteCount>,
}

impl EvidenceDiffArguments {
    pub fn into_target(self) -> Result<DiffTarget, EvidenceError> {
        match (self.left, self.right, self.collection, self.url) {
            (Some(left), Some(right), None, None) => Ok(DiffTarget::Pair {
                left: left.parse()?,
                right: right.parse()?,
            }),
            (None, None, Some(collection), Some(url)) => Ok(DiffTarget::LatestForUrl {
                collection,
                url: url.to_string(),
            }),
            _ => Err(EvidenceError::InvalidInput(
                "diff requires two references or --collection and --url".into(),
            )),
        }
    }
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceListArguments {
    pub collection: Option<CollectionName>,
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceVerifyArguments {
    /// Collection to verify (omit to verify all collections offline).
    pub collection: Option<CollectionName>,
}

#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceDeleteArguments {
    pub collection: CollectionName,
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub snapshot_id: Option<SnapshotId>,
    /// Delete the entire collection.
    #[arg(long)]
    #[serde(default)]
    pub all: bool,
}

impl EvidenceDeleteArguments {
    pub fn into_target(self) -> Result<(CollectionName, DeleteTarget), EvidenceError> {
        let target = match (self.snapshot_id, self.all) {
            (Some(id), false) => DeleteTarget::Snapshot(id),
            (None, true) => DeleteTarget::All,
            _ => {
                return Err(EvidenceError::InvalidInput(
                    "delete requires a snapshot ID or --all".into(),
                ))
            }
        };
        Ok((self.collection, target))
    }
}

fn outline_reference(s: &str) -> Result<crate::evidence::diff::DiffReference, String> {
    match s.parse() {
        Ok(r @ crate::evidence::diff::DiffReference::Snapshot { .. }) => Ok(r),
        _ => Err("outline expects collection/snapshot_id".into()),
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct EvidenceOutlineArguments {
    /// Collection and snapshot ID, separated by a slash.
    #[arg(value_parser = outline_reference)]
    pub snapshot: crate::evidence::diff::DiffReference,
    /// Skip this many units.
    #[arg(long, default_value_t)]
    pub offset: usize,
    /// Maximum number of units to list.
    #[arg(long, default_value_t)]
    pub limit: Bounded<1, 10000, 50>,
}

/// An unlisted file may only be restored, exported or purged by a local operator.
#[derive(clap::Args, Debug, Clone)]
#[command(group(clap::ArgGroup::new("decision").args(["restore","export","purge"]).multiple(false)))]
pub struct EvidenceRecoverArguments {
    pub collection: CollectionName,
    /// Bind the action to the exact preview returned by a prior inspection
    #[arg(long, requires = "decision")]
    pub preview: Option<Sha256Digest>,
    /// Restore a verified, intact snapshot to the manifest
    #[arg(long, requires = "preview", value_name = "ID")]
    pub restore: Option<String>,
    /// Permit a restored citation to become visible through the collection's MCP grant
    #[arg(long, requires = "restore")]
    pub allow_mcp_exposure: bool,
    /// Copy a candidate outside the archive without changing membership
    #[arg(long, requires_all = ["preview","to"], value_name="ID")]
    pub export: Option<String>,
    /// New private directory outside the evidence store
    #[arg(long, requires = "export", value_name = "NEW_DIRECTORY")]
    pub to: Option<PathBuf>,
    /// Remove a candidate, retaining any shared source bytes
    #[arg(long, requires = "preview", value_name = "ID")]
    pub purge: Option<String>,
}

impl EvidenceRecoverArguments {
    pub fn action(&self) -> Result<crate::evidence::ops::RecoveryAction<'_>, EvidenceError> {
        use crate::evidence::ops::RecoveryAction;
        match (
            self.preview.as_deref(),
            self.restore.as_deref(),
            self.export.as_deref(),
            self.to.as_deref(),
            self.purge.as_deref(),
            self.allow_mcp_exposure,
        ) {
            (None, None, None, None, None, false) => Ok(RecoveryAction::Preview),
            (Some(preview), Some(id), None, None, None, allow_mcp_exposure) => {
                Ok(RecoveryAction::Restore {
                    preview,
                    id,
                    allow_mcp_exposure,
                })
            }
            (Some(preview), None, Some(id), Some(to), None, false) => {
                Ok(RecoveryAction::Export { preview, id, to })
            }
            (Some(preview), None, None, None, Some(id), false) => {
                Ok(RecoveryAction::Purge { preview, id })
            }
            _ => Err(EvidenceError::InvalidInput(
                "choose one recovery action and provide the matching --preview digest".into(),
            )),
        }
    }
}
