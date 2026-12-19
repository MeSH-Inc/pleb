pub mod citation;
pub mod diff;
pub mod index;
pub mod ops;
pub mod search;
pub mod store;

pub use citation::{
    ByteSlice, CitationHandle, CitationLocator, CollectionName, SnapshotId, SnippetCitation,
};
pub use index::{
    index_projection, unit_index_sha256, PassageUnit, UnitKind, MAX_UNITS_PER_SNAPSHOT,
};
pub use store::{
    list_exposed_collections_readonly, CitationRead, CollectionManifest, CommitSnapshot,
    EvidenceStore, ExposedEvidenceCollection, LockedCollection, ManifestSnapshotEntry,
    SnapshotRead, SnapshotRecord, DEFAULT_MAX_SNAPSHOTS, DEFAULT_MAX_TOTAL_BYTES, MAX_SNAPSHOTS,
    MAX_TOTAL_BYTES,
};

use serde::{Deserialize, Serialize};

use crate::extract::{ExtractOptions, ExtractionScope, OutputFormat, RevealPolicy};
use crate::fetch::FetchError;

pub const EXTRACTOR_EPOCH: u32 = 4;

pub fn current_extractor_version() -> String {
    format!("pleb-extract-e{EXTRACTOR_EPOCH}")
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum McpAccess {
    #[default]
    None,
    ReadOnly,
    ReadWrite,
}

impl McpAccess {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
        }
    }
}

#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    PublicHttp,
    LocalImport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalExtractOptions {
    pub format: OutputFormat,
    pub scope: ExtractionScope,
    pub reveal: RevealPolicy,
    pub include_images: bool,
    pub include_links: bool,
    pub append_resources_manifest: bool,
}

impl CanonicalExtractOptions {
    /// The options every new snapshot is projected with. `auto` reads only the
    /// stored bytes, so the projection replays offline.
    pub const fn canonical() -> Self {
        Self {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            reveal: RevealPolicy::Auto,
            include_images: true,
            include_links: true,
            append_resources_manifest: false,
        }
    }

    pub fn to_extract_options(&self) -> ExtractOptions {
        ExtractOptions {
            format: self.format,
            scope: self.scope,
            reveal: self.reveal,
            include_images: self.include_images,
            include_links: self.include_links,
            ..ExtractOptions::default()
        }
    }
}

#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub record_verified: bool,
    pub projection_verified: bool,
    pub unit_verified: bool,
    pub blob_verified: Option<bool>,
}

#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("invalid citation: {0}")]
    InvalidCitation(String),
    #[error("evidence budget exceeded: {0}")]
    BudgetExceeded(String),
    #[error("evidence integrity mismatch: {0}")]
    IntegrityMismatch(String),
    #[error("unsupported evidence schema version {found} in {target} (supported: {supported})")]
    UnsupportedSchemaVersion {
        target: String,
        found: u32,
        supported: u32,
    },
    #[error("evidence not found: {0}")]
    NotFound(String),
    #[error("incomplete document: {0}")]
    IncompleteDocument(String),
    #[error("evidence access denied: {0}")]
    AccessDenied(String),
    #[error("evidence storage: {0}")]
    Storage(#[from] std::io::Error),
    #[error(transparent)]
    Fetch(#[from] FetchError),
}

impl EvidenceError {
    error_kinds! {
        Self::InvalidInput(_) => "invalid_input",
        Self::InvalidCitation(_) => "invalid_citation",
        Self::BudgetExceeded(_) => "budget_exceeded",
        Self::IntegrityMismatch(_) => "integrity_mismatch",
        Self::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
        Self::NotFound(_) => "not_found",
        Self::IncompleteDocument(_) => "incomplete_document",
        Self::AccessDenied(_) => "evidence_access_denied",
        Self::Storage(_) => "evidence_error",
        @forward Self::Fetch(error) => error.kind()
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Fetch(error) => error.exit_code(),
            Self::InvalidInput(_) | Self::InvalidCitation(_) => 6,
            Self::IntegrityMismatch(_)
            | Self::UnsupportedSchemaVersion { .. }
            | Self::BudgetExceeded(_) => 8,
            Self::NotFound(_)
            | Self::IncompleteDocument(_)
            | Self::AccessDenied(_)
            | Self::Storage(_) => 1,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
