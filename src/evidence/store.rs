mod directory;
mod recovery;
pub use recovery::{recover_evidence, RecoveryAction, RecoveryCandidate, RecoveryOutput};
pub(super) mod transaction;

use std::collections::{btree_map::Entry, BTreeMap, HashSet};
use std::io::{self, Read};
use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use self::directory::Directory;
use self::transaction::{
    checkpoint, remove_temps, snapshot_stem, Dirs, FileClaim, Operation, Stage, Transaction, INTENT,
};
use super::citation::valid_digest;
use super::index::verify_partition;
use super::{
    current_extractor_version, index_projection, unit_index_sha256, CanonicalExtractOptions,
    CitationHandle, CollectionName, EvidenceError, IntegrityReport, McpAccess, OriginKind,
    PassageUnit, SnapshotId,
};
use crate::extract::structure::DocumentStructure;
use crate::fetch::{
    sha256_hex, AcquiredRepresentation, ContentOutcome, ProjectedRepresentation, ProjectionRecipe,
};
use crate::fs_private::HeldLock;

pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_MAX_SNAPSHOTS: usize = 2_048;
pub const MAX_SNAPSHOTS: usize = 16_384;
const MANIFEST_VERSION: u32 = 1;
const SNAPSHOT_VERSION: u32 = 2;
const MANIFEST: &str = "manifest.json";
const REGISTRY_LOCK: &str = "_registry.lock";
const MCP_EXPOSURE_INDEX: &str = "_mcp_exposed.json";
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECORD_JSON_BYTES: usize = 4 * 1024 * 1024;

type ExposureIndex = BTreeMap<CollectionName, McpAccess>;

pub(super) fn collection_access_denied() -> EvidenceError {
    EvidenceError::AccessDenied("collection is not accessible over MCP".into())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSnapshotEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure_sha256: Option<String>,
    pub acquired_sha256: String,
    pub record_sha256: String,
    pub projected_sha256: String,
    /// Bytes of the record and projection. Blob bytes are counted once in total_bytes.
    pub bytes_on_disk: u64,
    pub captured_at_unix: u64,
    pub final_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_kind: Option<OriginKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_seq: Option<u64>,
    #[serde(flatten)]
    pub extensions: crate::json_fields::Extensions,
}

impl ManifestSnapshotEntry {
    fn from_record(record: &SnapshotRecord, encoded: &[u8]) -> Result<Self, EvidenceError> {
        let bytes_on_disk = (encoded.len() as u64)
            .checked_add(record.projected_bytes)
            .ok_or_else(|| integrity("snapshot size overflow"))?;
        Ok(Self {
            acquired_sha256: record.acquired_sha256.clone(),
            record_sha256: sha256_hex(encoded),
            structure_sha256: record.structure.as_ref().map(|s| s.sha256.clone()),
            projected_sha256: record.projected_sha256.clone(),
            bytes_on_disk,
            captured_at_unix: record.captured_at_unix,
            final_url: record.final_url.clone(),
            title: record.title.as_deref().map(summary_title),
            unit_count: Some(record.units.len()),
            origin_kind: Some(record.origin_kind),
            capture_seq: record.capture_seq,
            extensions: BTreeMap::new(),
        })
    }

    fn claims(
        &self,
        id: &SnapshotId,
        projected_bytes: u64,
        blob_bytes: Option<u64>,
    ) -> Vec<FileClaim> {
        let mut files = vec![
            FileClaim::new(
                record_filename(id),
                self.bytes_on_disk - projected_bytes,
                self.record_sha256.clone(),
            ),
            FileClaim::new(
                projection_filename(id),
                projected_bytes,
                self.projected_sha256.clone(),
            ),
        ];
        if let Some(bytes) = blob_bytes {
            files.push(FileClaim::new(
                blob_filename(&self.acquired_sha256),
                bytes,
                self.acquired_sha256.clone(),
            ));
        }
        files
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionManifest {
    pub schema_version: u32,
    pub collection: CollectionName,
    pub mcp_access: McpAccess,
    pub max_total_bytes: u64,
    pub max_snapshots: usize,
    pub total_bytes: u64,
    pub snapshots: BTreeMap<String, ManifestSnapshotEntry>,
    #[serde(flatten)]
    pub extensions: crate::json_fields::Extensions,
}

impl CollectionManifest {
    fn bind_extensions(&mut self, source: &[u8]) -> serde_json::Result<()> {
        use crate::json_fields::{bind, member, object};
        bind(&mut self.extensions, source)?;
        if self.snapshots.values().any(|s| !s.extensions.is_empty()) {
            let fields = object(source)?;
            let entries = object(member(&fields, "snapshots")?)?;
            for (id, entry) in &mut self.snapshots {
                bind(&mut entry.extensions, member(&entries, id)?)?;
            }
        }
        Ok(())
    }

    pub(super) fn require_access(&self, required: McpAccess) -> Result<(), EvidenceError> {
        require_access(self.mcp_access, required)
    }

    pub(super) fn empty(
        name: &CollectionName,
        max_total_bytes: u64,
        max_snapshots: usize,
        mcp_access: McpAccess,
    ) -> Result<Self, EvidenceError> {
        if !(1..=MAX_TOTAL_BYTES).contains(&max_total_bytes)
            || !(1..=MAX_SNAPSHOTS).contains(&max_snapshots)
        {
            return Err(EvidenceError::InvalidInput(
                "collection budget is out of range".into(),
            ));
        }
        Ok(Self {
            schema_version: MANIFEST_VERSION,
            collection: name.clone(),
            mcp_access,
            max_total_bytes,
            max_snapshots,
            total_bytes: 0,
            snapshots: BTreeMap::new(),
            extensions: BTreeMap::new(),
        })
    }
}

#[derive(Debug, Serialize, JsonSchema, PartialEq, Eq)]
pub struct CollectionSummary {
    pub collection: CollectionName,
    pub mcp_access: McpAccess,
    pub max_total_bytes: u64,
    pub max_snapshots: usize,
    pub total_bytes: u64,
    pub snapshot_count: usize,
}

impl From<&CollectionManifest> for CollectionSummary {
    fn from(manifest: &CollectionManifest) -> Self {
        Self {
            collection: manifest.collection.clone(),
            mcp_access: manifest.mcp_access,
            max_total_bytes: manifest.max_total_bytes,
            max_snapshots: manifest.max_snapshots,
            total_bytes: manifest.total_bytes,
            snapshot_count: manifest.snapshots.len(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct VerifyIssue {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    pub kind: String,
    pub detail: String,
}

impl VerifyIssue {
    pub(super) fn from_error(snapshot_id: Option<&str>, error: &EvidenceError) -> Self {
        Self {
            snapshot_id: snapshot_id.map(str::to_owned),
            kind: error.kind().into(),
            detail: error.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CollectionVerifyReport {
    pub collection: CollectionName,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u64>,
    pub snapshots_checked: usize,
    pub blobs_verified: usize,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orphan_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<VerifyIssue>,
}

fn require_access(actual: McpAccess, required: McpAccess) -> Result<(), EvidenceError> {
    let permitted = match required {
        McpAccess::None => true,
        McpAccess::ReadOnly => actual != McpAccess::None,
        McpAccess::ReadWrite => actual == McpAccess::ReadWrite,
    };
    permitted.then_some(()).ok_or_else(collection_access_denied)
}

fn default_record_schema_version() -> u32 {
    // Records predating an explicit schema_version always use the v1 encoding.
    1
}

#[derive(Deserialize)]
struct SourceDigest {
    acquired_sha256: String,
}

#[derive(Deserialize)]
struct SchemaVersionPeek {
    // Only a missing field can denote an implicit v1. Null is malformed.
    #[serde(default = "implicit_version")]
    schema_version: u64,
    structure: Option<serde::de::IgnoredAny>,
}

fn implicit_version() -> u64 {
    default_record_schema_version().into()
}

enum RecordSource {
    Bounded(Vec<u8>),
    VerifiedLegacy(u64),
}

/// Deserializing just the envelope skips unknown values without materializing
/// their strings. Serde still buffers top-level keys and tracks nesting in
/// ignored values. Bound both independently of the archive's collection cap.
struct VersionReader<'a> {
    source: io::Take<&'a std::fs::File>,
    digest: ring::digest::Context,
    depth: usize,
    key_bytes: Option<usize>,
    quoted: bool,
    escaped: bool,
}

impl Read for VersionReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        crate::work::checkpoint().map_err(io::Error::other)?;
        let count = self.source.read(buffer)?;
        let bytes = &buffer[..count];
        self.digest.update(bytes);
        for &byte in bytes {
            if self.quoted {
                if let Some(len) = &mut self.key_bytes {
                    *len += 1;
                    if *len > MAX_RECORD_JSON_BYTES {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
                continue;
            }
            match byte {
                b'"' => self.quoted = true,
                b'{' | b'[' => {
                    self.depth += 1;
                    if self.depth > MAX_RECORD_JSON_BYTES {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if self.depth == 1 && byte == b'{' {
                        self.key_bytes = Some(0);
                    }
                }
                b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                b',' if self.depth == 1 => self.key_bytes = Some(0),
                b':' if self.depth == 1 => self.key_bytes = None,
                _ => {}
            }
        }
        Ok(count)
    }
}

fn oversized_record_envelope(
    file: &std::fs::File,
    size: u64,
    expected: &str,
    name: &str,
) -> Result<SchemaVersionPeek, EvidenceError> {
    let mut reader = VersionReader {
        source: file.take(size + 1),
        digest: ring::digest::Context::new(&ring::digest::SHA256),
        depth: 0,
        key_bytes: None,
        quoted: false,
        escaped: false,
    };
    // Parse through EOF. Neither a version prefix nor unverified bytes are
    // sufficient to classify an unsupported archive.
    let envelope = serde_json::from_reader::<_, SchemaVersionPeek>(io::BufReader::new(&mut reader));
    crate::work::checkpoint()?;
    let envelope = envelope.map_err(|_| integrity(name))?;
    if reader.source.limit() != 1 || crate::sha256_digest_hex(reader.digest.finish()) != expected {
        return Err(integrity(name));
    }
    Ok(envelope)
}

trait Versioned: serde::de::DeserializeOwned {
    const LATEST: u32;
    fn version(&self) -> u32;
}

impl Versioned for CollectionManifest {
    const LATEST: u32 = MANIFEST_VERSION;
    fn version(&self) -> u32 {
        self.schema_version
    }
}

impl Versioned for SnapshotRecord {
    const LATEST: u32 = SNAPSHOT_VERSION;
    fn version(&self) -> u32 {
        self.schema_version
    }
}

fn check_version<T: Versioned>(found: u64, target: &str) -> Result<(), EvidenceError> {
    if (1..=u64::from(T::LATEST)).contains(&found) {
        return Ok(());
    }
    Err(EvidenceError::UnsupportedSchemaVersion {
        target: target.into(),
        found,
        supported: T::LATEST,
    })
}

fn decode_versioned<T: Versioned>(bytes: &[u8], target: &str) -> Result<T, EvidenceError> {
    match serde_json::from_slice::<T>(bytes) {
        Ok(value) => {
            check_version::<T>(value.version().into(), target)?;
            Ok(value)
        }
        Err(error) => {
            peek_schema_version::<T>(bytes, target)?;
            Err(integrity(&format!("{target}: {error}")))
        }
    }
}

fn peek_schema_version<T: Versioned>(bytes: &[u8], target: &str) -> Result<(), EvidenceError> {
    if let Ok(envelope) = serde_json::from_slice::<SchemaVersionPeek>(bytes) {
        check_version::<T>(envelope.schema_version, target)?;
    }
    Ok(())
}

/// A captured interpretation belongs to one source, projection and extraction
/// recipe. The surrounding record and snapshot ID also commit to this digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedStructure {
    pub index: DocumentStructure,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    #[serde(default = "default_record_schema_version")]
    pub schema_version: u32,
    pub snapshot_id: SnapshotId,
    pub collection: CollectionName,
    pub origin_kind: OriginKind,
    pub requested_url: Option<String>,
    pub final_url: Option<String>,
    pub representation_url: Option<String>,
    pub status_code: Option<u16>,
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness_flags: Option<u32>,
    pub warning: Option<String>,
    pub acquired_sha256: String,
    pub source_bytes: u64,
    pub projected_sha256: String,
    pub projected_bytes: u64,
    pub unit_index_sha256: String,
    pub extractor_version: String,
    pub extract_options: CanonicalExtractOptions,
    pub recipe: ProjectionRecipe,
    pub captured_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_seq: Option<u64>,
    pub units: Vec<PassageUnit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<CapturedStructure>,
}

impl SnapshotRecord {
    fn structure_digest(&self, index: &DocumentStructure) -> Result<String, EvidenceError> {
        Ok(sha256_hex(&json_bytes(&(
            "pleb-captured-structure-v1",
            &self.acquired_sha256,
            &self.projected_sha256,
            &self.recipe,
            &self.extract_options,
            &self.extractor_version,
            self.completeness_flags,
            index,
        ))?))
    }

    fn verify_identity(
        &self,
        entry: &ManifestSnapshotEntry,
        name: &str,
    ) -> Result<(), EvidenceError> {
        match (
            self.schema_version,
            &self.structure,
            &entry.structure_sha256,
        ) {
            (1, None, None) => {
                // Pre-sequence records used the package version or extractor
                // epochs through e8. No e9 or later capture omits the sequence.
                if self.capture_seq.is_none() {
                    let version = &self.extractor_version;
                    let epoch = version
                        .strip_prefix("pleb-extract-e")
                        .or_else(|| version.rsplit_once("+e").map(|(_, e)| e));
                    if epoch
                        .and_then(|e| e.parse::<u32>().ok())
                        .is_some_and(|e| e <= 8)
                    {
                        return Ok(());
                    }
                    return Err(integrity(name));
                }
            }
            (SNAPSHOT_VERSION, Some(structure), Some(expected)) => {
                if structure.sha256 != *expected
                    || structure.sha256 != self.structure_digest(&structure.index)?
                {
                    return Err(integrity(name));
                }
            }
            _ => return Err(integrity(name)),
        }
        // Sequenced v1 and v2 records both bind provenance into their IDs.
        // Stripping a structure and rehashing the manifest cannot turn a v2
        // citation into an apparently valid v1 read.
        let sequence = self
            .capture_seq
            .filter(|&n| n != 0)
            .ok_or_else(|| integrity(name))?;
        let mut identity = snapshot_provenance(self)?;
        identity.extend_from_slice(&sequence.to_be_bytes());
        if SnapshotId::derive(&identity) != self.snapshot_id {
            return Err(integrity(name));
        }
        Ok(())
    }
}

pub struct CommitSnapshot<'input> {
    pub origin_kind: OriginKind,
    pub requested_url: Option<&'input str>,
    pub final_url: Option<&'input str>,
    pub representation_url: Option<&'input str>,
    pub status_code: Option<u16>,
    pub content_type: Option<&'input str>,
    pub strategy: &'input str,
    pub raw_bytes: &'input [u8],
    pub recipe: &'input ProjectionRecipe,
    pub projected: &'input ProjectedRepresentation,
}

impl<'input> CommitSnapshot<'input> {
    pub(super) fn public_http(
        acquired: &'input AcquiredRepresentation,
        projected: &'input ProjectedRepresentation,
    ) -> (Self, &'input str) {
        (
            Self {
                origin_kind: OriginKind::PublicHttp,
                requested_url: Some(&acquired.requested_url),
                final_url: Some(&acquired.final_url),
                representation_url: acquired.representation_url.as_deref(),
                status_code: Some(acquired.status_code),
                content_type: acquired.content_type.as_deref(),
                strategy: &acquired.strategy,
                raw_bytes: &acquired.raw_bytes,
                recipe: &acquired.recipe,
                projected,
            },
            &acquired.acquired_sha256,
        )
    }

    fn record(
        &self,
        name: &CollectionName,
        admitted_digest: Option<&str>,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let params = self;
        if params.projected.content_outcome != ContentOutcome::Complete {
            return Err(EvidenceError::IncompleteDocument(
                params.projected.content_outcome.as_str().into(),
            ));
        }
        if params.raw_bytes.is_empty() || params.projected.document.content.trim().is_empty() {
            return Err(EvidenceError::IncompleteDocument(
                "empty source or projection".into(),
            ));
        }
        let projection = &params.projected.document.content;
        let units = index_projection(projection, &params.projected.units_hint)?;
        let empty = DocumentStructure::default();
        let index = params
            .projected
            .document
            .structure
            .as_ref()
            .unwrap_or(&empty);
        index.validate(projection).map_err(integrity)?;
        // Count escaped JSON bytes from borrowed fields and the bounded index
        // before allocating owned provenance or a serialized record buffer.
        validate_record_size(&(
            params.requested_url,
            params.final_url,
            params.representation_url,
            params.content_type,
            params.strategy,
            &params.projected.document.title,
            &params.projected.document.warning,
            params.recipe,
            &units,
            index,
        ))?;
        let mut record = SnapshotRecord {
            schema_version: SNAPSHOT_VERSION,
            snapshot_id: SnapshotId::derive(b""),
            collection: name.clone(),
            origin_kind: params.origin_kind,
            requested_url: params.requested_url.map(str::to_owned),
            final_url: params.final_url.map(str::to_owned),
            representation_url: params
                .representation_url
                .filter(|url| Some(*url) != params.final_url)
                .map(str::to_owned),
            status_code: params.status_code,
            content_type: params.content_type.map(str::to_owned),
            title: params.projected.document.title.clone(),
            strategy: params.strategy.to_owned(),
            content_outcome: params.projected.content_outcome,
            completeness_flags: Some(params.projected.document.completeness.bits()),
            warning: params.projected.document.warning.clone(),
            acquired_sha256: admitted_digest
                .map_or_else(|| sha256_hex(params.raw_bytes), str::to_owned),
            source_bytes: params.raw_bytes.len() as u64,
            projected_sha256: sha256_hex(projection.as_bytes()),
            projected_bytes: projection.len() as u64,
            unit_index_sha256: unit_index_sha256(&units),
            extractor_version: current_extractor_version(),
            extract_options: CanonicalExtractOptions::canonical(),
            recipe: params.recipe.clone(),
            captured_at_unix: crate::policy::page_cache::now_unix_secs(),
            capture_seq: None,
            units,
            structure: None,
        };
        record.structure = Some(CapturedStructure {
            index: index.clone(),
            sha256: record.structure_digest(index)?,
        });
        Ok(record)
    }
}

#[derive(Debug)]
pub struct SnapshotRead {
    pub record: SnapshotRecord,
    pub projection: String,
    pub integrity: IntegrityReport,
}

#[derive(Debug)]
pub struct CitationRead {
    pub record: SnapshotRecord,
    projection: String,
    pub unit: Option<PassageUnit>,
    pub byte_range: std::ops::Range<usize>,
    pub integrity: IntegrityReport,
}

impl CitationRead {
    pub fn passage(&self) -> &str {
        &self.projection[self.byte_range.clone()]
    }
}

/// Summary of one evidence collection exposed to MCP readers/writers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExposedEvidenceCollection {
    pub collection: String,
    pub mcp_access: McpAccess,
}

/// Lists evidence collections exposed to MCP (`read_only` or `read_write`) without creating any
/// directories, files, or lock state when no evidence store exists.
pub fn list_exposed_collections_readonly(state_dir: &Path) -> Vec<ExposedEvidenceCollection> {
    let Ok(Some(store)) = EvidenceStore::open_existing_with_access(state_dir, McpAccess::ReadOnly)
    else {
        return Vec::new();
    };
    let Ok(summaries) = store.list_collections_with_access(McpAccess::ReadOnly) else {
        return Vec::new();
    };
    summaries
        .into_iter()
        .map(|summary| ExposedEvidenceCollection {
            collection: summary.collection.to_string(),
            mcp_access: summary.mcp_access,
        })
        .collect()
}

pub struct EvidenceStore {
    directory: Directory,
    locks: Directory,
}

pub struct LockedCollection {
    directory: Directory,
    blobs: Directory,
    snapshots: Directory,
    manifest: CollectionManifest,
    _lock: HeldLock,
}

impl EvidenceStore {
    /// Open the evidence store, creating private directories as needed.
    pub fn new(state_dir: &Path) -> Result<Self, EvidenceError> {
        let state = Directory::open_or_create_state(state_dir)?;
        let directory = state.open_or_create("evidence")?;
        let locks = directory.open_or_create(".locks")?;
        let store = Self { directory, locks };
        let _registry = store.locks.create_lock(REGISTRY_LOCK)?;
        store.ensure_exposure_index()?;
        Ok(store)
    }

    fn ensure_exposure_index(&self) -> Result<(), EvidenceError> {
        if self.read_exposure_index()?.is_none() {
            self.write_exposure_index(&ExposureIndex::new())?;
        }
        Ok(())
    }

    /// Open only an already initialized store, without creating directories or lock files.
    pub fn open_existing(state_dir: &Path) -> Result<Option<Self>, EvidenceError> {
        Self::open_existing_with_access(state_dir, McpAccess::None)
    }

    pub(super) fn open_existing_with_access(
        state_dir: &Path,
        required: McpAccess,
    ) -> Result<Option<Self>, EvidenceError> {
        let state = match Directory::open_state(state_dir) {
            Ok(state) => state,
            Err(EvidenceError::Storage(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let Some(directory) = state.open_optional("evidence")? else {
            return Ok(None);
        };
        let locks = match directory.open_optional(".locks")? {
            Some(locks) => locks,
            None if required != McpAccess::None => return Ok(None),
            None if collection_names(&directory)?.is_empty() => return Ok(None),
            None => return Err(integrity(".locks")),
        };
        Ok(Some(Self { directory, locks }))
    }

    fn read_exposure_index(&self) -> Result<Option<ExposureIndex>, EvidenceError> {
        let Some(bytes) = self
            .locks
            .read_optional(MCP_EXPOSURE_INDEX, MAX_MANIFEST_BYTES)?
        else {
            return Ok(None);
        };
        let exposed: ExposureIndex = decode_json(&bytes, MCP_EXPOSURE_INDEX)?;
        if exposed.values().any(|access| *access == McpAccess::None) {
            return Err(integrity(MCP_EXPOSURE_INDEX));
        }
        Ok(Some(exposed))
    }

    fn write_exposure_index(&self, index: &ExposureIndex) -> Result<(), EvidenceError> {
        let encoded = json_bytes(index)?;
        if encoded.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(EvidenceError::BudgetExceeded(
                "MCP exposure index byte limit".into(),
            ));
        }
        self.locks.replace(MCP_EXPOSURE_INDEX, &encoded)
    }

    // The caller holds the exclusive registry lock.
    fn set_exposure(&self, name: &CollectionName, access: McpAccess) -> Result<(), EvidenceError> {
        let Some(mut index) = self.read_exposure_index()? else {
            return if access == McpAccess::None {
                Ok(())
            } else {
                Err(integrity(MCP_EXPOSURE_INDEX))
            };
        };
        let previous = if access == McpAccess::None {
            index.remove(name)
        } else {
            index.insert(name.clone(), access)
        };
        if previous.unwrap_or_default() == access {
            // A prior writer may have been interrupted between rename and sync.
            self.locks.sync()
        } else {
            self.write_exposure_index(&index)
        }
    }

    fn authorize_collections(
        &self,
        names: &[&CollectionName],
        required: McpAccess,
    ) -> Result<Option<HeldLock>, EvidenceError> {
        if required == McpAccess::None {
            return Ok(None);
        }
        let registry = self
            .locks
            .lock_optional(REGISTRY_LOCK, false)?
            .ok_or_else(collection_access_denied)?;
        let index = self
            .read_exposure_index()?
            .ok_or_else(collection_access_denied)?;
        for name in names {
            require_access(index.get(*name).copied().unwrap_or_default(), required)?;
        }
        // A crash between registry replacement and publication, or after a
        // delete rename, can leave a registry entry without a collection.
        for name in names {
            if !self.directory.exists(name.as_str())? {
                return Err(collection_access_denied());
            }
        }
        Ok(Some(registry))
    }

    pub fn init_collection(
        &self,
        name: &CollectionName,
        max_total_bytes: u64,
        max_snapshots: usize,
        mcp_access: McpAccess,
    ) -> Result<CollectionManifest, EvidenceError> {
        self.initialize_collection(name, max_total_bytes, max_snapshots, mcp_access)
            .map(|(manifest, _)| manifest)
    }

    pub(super) fn initialize_collection(
        &self,
        name: &CollectionName,
        max_total_bytes: u64,
        max_snapshots: usize,
        mcp_access: McpAccess,
    ) -> Result<(CollectionManifest, bool), EvidenceError> {
        let manifest = CollectionManifest::empty(name, max_total_bytes, max_snapshots, mcp_access)?;
        let _registry = self.locks.lock(REGISTRY_LOCK, true)?;
        if let Some(directory) = self.directory.open_optional(name.as_str())? {
            let lock = self.collection_lock(name, true)?;
            let mut collection = LockedCollection::open(directory, name, lock)?;
            if collection.manifest.max_total_bytes != max_total_bytes
                || collection.manifest.max_snapshots != max_snapshots
                || collection.manifest.mcp_access != mcp_access
            {
                return Err(EvidenceError::InvalidInput(
                    "collection already exists with different budgets or access".into(),
                ));
            }
            let verified = collection.prepare_mutation(true)?;
            if collection.manifest.total_bytes != verified.total_bytes {
                collection.manifest.total_bytes = verified.total_bytes;
                collection.write_manifest()?;
            }
            if mcp_access != McpAccess::None {
                self.set_exposure(name, mcp_access)?;
            }
            return Ok((collection.manifest, false));
        }
        let _lock = self.create_collection_lock(name)?;
        let (directory, _, _) = self.prepare_collection(name)?;
        let encoded = encode_manifest(&manifest)?;
        Transaction::begin(&directory, name, Operation::Publish, &encoded, Vec::new())?;
        directory.replace(MANIFEST, &encoded)?;
        checkpoint(Stage::Manifest)?;
        self.publish_collection(&manifest)?;
        checkpoint(Stage::Published)?;
        Transaction::finish(&directory)?;
        Ok((manifest, true))
    }

    fn prepare_collection(
        &self,
        name: &CollectionName,
    ) -> Result<(Directory, Directory, Directory), EvidenceError> {
        self.clear_retired_collection(name, "delete")?;
        self.clear_retired_collection(name, "init")?;
        let directory = self.directory.create(&retired_name(name, "init"))?;
        let blobs = directory.create("blobs")?;
        let snapshots = directory.create("snapshots")?;
        Ok((directory, blobs, snapshots))
    }

    fn publish_collection(&self, manifest: &CollectionManifest) -> Result<(), EvidenceError> {
        let name = &manifest.collection;
        // Record exposure before publishing the directory. The registry lock
        // covers both steps; readers ignore interrupted publications.
        self.set_exposure(name, manifest.mcp_access)?;
        self.directory
            .rename(&retired_name(name, "init"), name.as_str())
    }

    pub fn lock_collection(
        &self,
        name: &CollectionName,
    ) -> Result<LockedCollection, EvidenceError> {
        self.open_collection(name, false)
    }

    pub(super) fn lock_collection_with_access(
        &self,
        name: &CollectionName,
        required: McpAccess,
    ) -> Result<LockedCollection, EvidenceError> {
        let _registry = self.authorize_collections(&[name], required)?;
        let collection = self.lock_collection(name)?;
        collection.manifest.require_access(required)?;
        Ok(collection)
    }

    pub(super) fn lock_two_collections_with_access(
        &self,
        first: &CollectionName,
        second: &CollectionName,
        required: McpAccess,
    ) -> Result<(LockedCollection, Option<LockedCollection>), EvidenceError> {
        let _registry = self.authorize_collections(&[first, second], required)?;
        let (earlier, later) = self.lock_two_collections(first, second)?;
        earlier.manifest.require_access(required)?;
        if let Some(later) = &later {
            later.manifest.require_access(required)?;
        }
        Ok((earlier, later))
    }

    /// Return the collections in lexicographic order. Equal names share one guard.
    pub fn lock_two_collections(
        &self,
        first: &CollectionName,
        second: &CollectionName,
    ) -> Result<(LockedCollection, Option<LockedCollection>), EvidenceError> {
        let (earlier, later) = if first <= second {
            (first, second)
        } else {
            (second, first)
        };
        let earlier_guard = self.lock_collection(earlier)?;
        let later_guard = (earlier != later)
            .then(|| self.lock_collection(later))
            .transpose()?;
        Ok((earlier_guard, later_guard))
    }

    pub fn commit_snapshot(
        &self,
        name: &CollectionName,
        params: CommitSnapshot<'_>,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let record = params.record(name, None)?;
        self.commit(params, record, None, McpAccess::None, |_| Ok(()))
    }

    pub(super) fn commit_into_existing(
        state_dir: &Path,
        collection: &CollectionName,
        params: CommitSnapshot<'_>,
        admitted_digest: Option<&str>,
        check_existing: impl FnOnce(&CollectionManifest) -> Result<(), EvidenceError>,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let record = params.record(collection, admitted_digest)?;
        Self::open_existing(state_dir)?
            .ok_or_else(|| EvidenceError::NotFound(collection.to_string()))?
            .commit(params, record, None, McpAccess::None, check_existing)
    }

    pub(super) fn commit_with_initial_manifest(
        state_dir: &Path,
        initial: CollectionManifest,
        params: CommitSnapshot<'_>,
        admitted_digest: Option<&str>,
        required_access: McpAccess,
        check_existing: impl FnOnce(&CollectionManifest) -> Result<(), EvidenceError>,
        preflight: impl FnOnce(&SnapshotRecord) -> Result<(), EvidenceError>,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let record = params.record(&initial.collection, admitted_digest)?;
        // The provisional ID and every committed ID have identical wire lengths.
        preflight(&record)?;
        if required_access != McpAccess::None {
            return Self::open_existing_with_access(state_dir, required_access)?
                .ok_or_else(collection_access_denied)?
                .commit(params, record, None, required_access, check_existing);
        }
        // A rejected first write must not leave a registry or collection lock file.
        // The provisional ID has the same encoded length as every committed ID.
        let initial_bytes =
            record.source_bytes + record.projected_bytes + record_encoded_len(&record)? as u64;
        if initial_bytes > initial.max_total_bytes {
            let existing = Self::open_existing(state_dir)?;
            let present = match &existing {
                Some(store) => match store.lock_collection(&initial.collection) {
                    Ok(_) => true,
                    Err(EvidenceError::NotFound(_)) => false,
                    Err(error) => return Err(error),
                },
                None => false,
            };
            if !present {
                return Err(EvidenceError::BudgetExceeded(
                    "collection byte limit".into(),
                ));
            }
        }
        Self::new(state_dir)?.commit(
            params,
            record,
            Some(initial),
            required_access,
            check_existing,
        )
    }

    fn commit(
        &self,
        params: CommitSnapshot<'_>,
        record: SnapshotRecord,
        initial: Option<CollectionManifest>,
        required_access: McpAccess,
        check_existing: impl FnOnce(&CollectionManifest) -> Result<(), EvidenceError>,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let name = &record.collection;
        let registry = initial
            .as_ref()
            .map(|_| self.locks.lock(REGISTRY_LOCK, true))
            .transpose()?;
        let access = self.authorize_collections(&[name], required_access)?;
        let directory = if initial.is_some() {
            self.directory.open_optional(name.as_str())?
        } else {
            None
        };
        let mut existing = match directory {
            Some(directory) => Some(LockedCollection::open(
                directory,
                name,
                self.collection_lock(name, true)?,
            )?),
            None if initial.is_none() => Some(self.open_collection(name, true)?),
            None => None,
        };
        drop(access);
        if let Some(collection) = &mut existing {
            drop(registry);
            collection.manifest.require_access(required_access)?;
            check_existing(&collection.manifest)?;
            let verified = collection.prepare_mutation(false)?;
            let existing_size = verified.blob_sizes.get(&record.acquired_sha256);
            if existing_size.is_some_and(|size| *size != record.source_bytes) {
                return Err(integrity("blob size conflict"));
            }
            let accounting = CommitAccounting {
                total_bytes: verified.total_bytes,
                blob_exists: existing_size.is_some(),
            };
            let directories = (
                &collection.directory,
                &collection.blobs,
                &collection.snapshots,
            );
            self.commit_to(
                &mut collection.manifest,
                accounting,
                Some(directories),
                params,
                record,
            )
        } else {
            let mut manifest = initial.expect("a new collection has an initial manifest");
            let _lock = self.create_collection_lock(name)?;
            self.commit_to(
                &mut manifest,
                CommitAccounting::default(),
                None,
                params,
                record,
            )
        }
    }

    fn commit_to(
        &self,
        manifest: &mut CollectionManifest,
        accounting: CommitAccounting,
        directories: Option<Dirs<'_>>,
        params: CommitSnapshot<'_>,
        mut record: SnapshotRecord,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let name = &manifest.collection;
        let projection = &params.projected.document.content;
        let sequence_name = format!("{name}.sequence");
        let mut sequence = match self.locks.read_optional(&sequence_name, 8)? {
            Some(bytes) => {
                u64::from_be_bytes(bytes.try_into().map_err(|_| integrity(&sequence_name))?)
            }
            None if manifest.snapshots.is_empty() => 0,
            None => return Err(integrity(&sequence_name)),
        };
        if let Some(max_capture_seq) = manifest
            .snapshots
            .values()
            .filter_map(|entry| entry.capture_seq)
            .max()
        {
            sequence = sequence.max(max_capture_seq);
        }
        let provenance = snapshot_provenance(&record)?;
        loop {
            sequence = sequence.checked_add(1).ok_or_else(|| {
                EvidenceError::BudgetExceeded("snapshot sequence exhausted".into())
            })?;
            let mut identity = provenance.clone();
            identity.extend_from_slice(&sequence.to_be_bytes());
            let candidate = SnapshotId::derive(&identity);
            let occupied = if let Some((_, _, snapshots)) = directories {
                snapshots.exists(&record_filename(&candidate))?
                    || snapshots.exists(&projection_filename(&candidate))?
            } else {
                false
            };
            if !manifest.snapshots.contains_key(candidate.as_str()) && !occupied {
                record.snapshot_id = candidate;
                record.capture_seq = Some(sequence);
                break;
            }
        }
        let encoded = encode_record(&record)?;
        let blob_is_new = !accounting.blob_exists;
        let bytes_on_disk = encoded.len() as u64 + record.projected_bytes;
        let total_bytes = accounting
            .total_bytes
            .checked_add(bytes_on_disk)
            .and_then(|total| total.checked_add(if blob_is_new { record.source_bytes } else { 0 }))
            .filter(|total| *total <= manifest.max_total_bytes)
            .ok_or_else(|| EvidenceError::BudgetExceeded("collection byte limit".into()))?;
        if manifest.snapshots.len() >= manifest.max_snapshots {
            return Err(EvidenceError::BudgetExceeded(
                "collection snapshot limit".into(),
            ));
        }
        let entry = ManifestSnapshotEntry::from_record(&record, &encoded)?;
        let files = entry.claims(
            &record.snapshot_id,
            record.projected_bytes,
            blob_is_new.then_some(record.source_bytes),
        );
        manifest
            .snapshots
            .insert(record.snapshot_id.to_string(), entry);
        manifest.total_bytes = total_bytes;
        let encoded_manifest = encode_manifest(manifest)?;

        let prepared;
        let (directory, blobs, snapshots) = if let Some(dirs) = directories {
            dirs
        } else {
            prepared = self.prepare_collection(name)?;
            (&prepared.0, &prepared.1, &prepared.2)
        };
        Transaction::begin(
            directory,
            name,
            Operation::Publish,
            &encoded_manifest,
            files,
        )?;
        // Reserve the sequence durably before publishing files. The lock inode and
        // high-water mark both survive collection deletion.
        self.locks
            .replace(&sequence_name, &sequence.to_be_bytes())?;
        checkpoint(Stage::Sequence)?;
        if blob_is_new {
            blobs.publish(&blob_filename(&record.acquired_sha256), params.raw_bytes)?;
            blobs.sync()?;
        }
        checkpoint(Stage::Blob)?;
        snapshots.publish(
            &projection_filename(&record.snapshot_id),
            projection.as_bytes(),
        )?;
        checkpoint(Stage::Projection)?;
        snapshots.publish(&record_filename(&record.snapshot_id), &encoded)?;
        snapshots.sync()?;
        checkpoint(Stage::Record)?;
        directory.replace(MANIFEST, &encoded_manifest)?;
        checkpoint(Stage::Manifest)?;
        if directories.is_none() {
            self.publish_collection(manifest)?;
        }
        checkpoint(Stage::Published)?;
        Transaction::finish(directory)?;
        Ok(record)
    }

    pub fn read_citation(
        &self,
        handle: &CitationHandle,
        verify_blob: bool,
    ) -> Result<CitationRead, EvidenceError> {
        self.lock_collection(&handle.collection)?
            .read_citation(handle, verify_blob)
    }

    pub fn read_snapshot_and_projection(
        &self,
        name: &CollectionName,
        snapshot_id: &SnapshotId,
        verify_blob: bool,
    ) -> Result<SnapshotRead, EvidenceError> {
        self.lock_collection(name)?
            .read_snapshot_and_projection(snapshot_id, verify_blob)
    }

    pub fn read_verified_blob(
        &self,
        name: &CollectionName,
        digest: &str,
    ) -> Result<Vec<u8>, EvidenceError> {
        self.lock_collection(name)?.read_verified_blob(digest)
    }

    pub fn list_collections(&self) -> Result<Vec<CollectionSummary>, EvidenceError> {
        self.list_collections_with_access(McpAccess::None)
    }

    pub(super) fn existing_collection_names(&self) -> Result<Vec<CollectionName>, EvidenceError> {
        let _registry = self.locks.lock_optional(REGISTRY_LOCK, false)?;
        collection_names(&self.directory)
    }

    pub(super) fn list_collections_with_access(
        &self,
        required: McpAccess,
    ) -> Result<Vec<CollectionSummary>, EvidenceError> {
        let registry = self.locks.lock_optional(REGISTRY_LOCK, false)?;
        let names = if required == McpAccess::None {
            collection_names(&self.directory)?
        } else if registry.is_some() {
            self.read_exposure_index()?
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, access)| require_access(*access, required).is_ok())
                .map(|(name, _)| name)
                .collect()
        } else {
            Vec::new()
        };
        let mut summaries = Vec::with_capacity(names.len());
        for name in names {
            crate::work::checkpoint()?;
            if required != McpAccess::None && !self.directory.exists(name.as_str())? {
                continue;
            }
            let collection = self.lock_collection(&name)?;
            collection.manifest.require_access(required)?;
            summaries.push(CollectionSummary::from(&collection.manifest));
        }
        Ok(summaries)
    }

    pub fn list_snapshots(
        &self,
        name: &CollectionName,
    ) -> Result<CollectionManifest, EvidenceError> {
        Ok(self.lock_collection(name)?.manifest)
    }

    pub fn delete_snapshot(
        &self,
        name: &CollectionName,
        snapshot_id: &SnapshotId,
    ) -> Result<CollectionManifest, EvidenceError> {
        self.delete_snapshot_with_access(name, snapshot_id, McpAccess::None)
    }

    pub(super) fn delete_snapshot_with_access(
        &self,
        name: &CollectionName,
        snapshot_id: &SnapshotId,
        required_access: McpAccess,
    ) -> Result<CollectionManifest, EvidenceError> {
        let registry = self.authorize_collections(&[name], required_access)?;
        let mut collection = self.open_collection(name, true)?;
        drop(registry);
        collection.manifest.require_access(required_access)?;
        let verified = collection.prepare_mutation(false)?;
        let removed = collection
            .manifest
            .snapshots
            .remove(snapshot_id.as_str())
            .ok_or_else(|| EvidenceError::NotFound(snapshot_id.to_string()))?;
        let unreferenced = !collection
            .manifest
            .snapshots
            .values()
            .any(|entry| entry.acquired_sha256 == removed.acquired_sha256);
        let blob_bytes = unreferenced.then(|| verified.blob_sizes[&removed.acquired_sha256]);
        let projection_bytes = collection
            .snapshots
            .file_size(&projection_filename(snapshot_id), removed.bytes_on_disk)?;
        let files = removed.claims(snapshot_id, projection_bytes, blob_bytes);
        collection.manifest.total_bytes = verified
            .total_bytes
            .checked_sub(removed.bytes_on_disk)
            .and_then(|bytes| bytes.checked_sub(blob_bytes.unwrap_or(0)))
            .ok_or_else(|| integrity("invalid snapshot accounting"))?;
        collection.publish_change(Operation::Remove, files)?;
        Ok(collection.manifest)
    }

    pub fn delete_collection(&self, name: &CollectionName) -> Result<(), EvidenceError> {
        let _registry = self.locks.lock(REGISTRY_LOCK, true)?;
        let dir = self.directory.open_optional(name.as_str())?;
        if dir.is_none() {
            if self.directory.exists(&retired_name(name, "delete"))? {
                let _lock = self.collection_lock(name, true)?;
                self.set_exposure(name, McpAccess::None)?;
                return self.clear_retired_collection(name, "delete");
            }
            return Err(EvidenceError::NotFound(name.to_string()));
        }
        let lock = self.collection_lock(name, true)?;
        let collection = LockedCollection::open(dir.expect("present collection"), name, lock)?;
        // Whole-collection deletion remains available for damaged *listed*
        // bytes, but it never resolves unlisted membership implicitly.
        if collection.directory.exists(INTENT)? {
            collection.prepare_mutation(true)?;
        }
        collection.require_no_unlisted()?;
        transaction::require_known_root(&collection.directory)?;
        for (child, dir) in [
            ("snapshots", &collection.snapshots),
            ("blobs", &collection.blobs),
        ] {
            transaction::require_members(dir, child, Some(&collection.manifest))?;
        }
        self.clear_retired_collection(name, "delete")?;
        let encoded = collection
            .directory
            .read_required(MANIFEST, MAX_MANIFEST_BYTES)?;
        Transaction::begin(
            &collection.directory,
            name,
            Operation::Retire,
            &encoded,
            Vec::new(),
        )?;
        self.directory
            .rename(name.as_str(), &retired_name(name, "delete"))?;
        checkpoint(Stage::Published)?;
        self.set_exposure(name, McpAccess::None)?;
        self.clear_retired_collection(name, "delete")
    }

    fn collection_lock(
        &self,
        name: &CollectionName,
        exclusive: bool,
    ) -> Result<HeldLock, EvidenceError> {
        self.locks.lock(&format!("{name}.lock"), exclusive)
    }

    fn create_collection_lock(&self, name: &CollectionName) -> Result<HeldLock, EvidenceError> {
        self.locks.create_lock(&format!("{name}.lock"))
    }

    fn open_collection(
        &self,
        name: &CollectionName,
        exclusive: bool,
    ) -> Result<LockedCollection, EvidenceError> {
        if !self.directory.exists(name.as_str())? {
            return Err(EvidenceError::NotFound(name.to_string()));
        }
        let lock = self.collection_lock(name, exclusive)?;
        let directory = self
            .directory
            .open_optional(name.as_str())?
            .ok_or_else(|| EvidenceError::NotFound(name.to_string()))?;
        LockedCollection::open(directory, name, lock)
    }

    fn clear_retired_collection(
        &self,
        name: &CollectionName,
        operation: &str,
    ) -> Result<(), EvidenceError> {
        let retired = retired_name(name, operation);
        let Some(directory) = self.directory.open_optional(&retired)? else {
            return Ok(());
        };
        // A retired directory is outside the registry. Crash recovery may encounter
        // any prefix of creation or deletion here. Make the retirement durable
        // before modifying contents that a crash could otherwise make live again.
        self.directory.sync()?;
        Transaction::validate_staging(&directory, name, operation == "init")?;
        for subdirectory in ["snapshots", "blobs"] {
            if let Some(entries) = directory.open_optional(subdirectory)? {
                for file in entries.names()? {
                    entries.unlink(&file)?;
                }
                entries.sync()?;
                directory.remove_directory(subdirectory)?;
            }
        }
        directory.sync()?;
        checkpoint(Stage::RetiredFiles)?;
        directory.unlink_if_present(MANIFEST)?;
        directory.sync()?;
        checkpoint(Stage::RetiredManifest)?;
        directory.unlink_if_present(INTENT)?;
        directory.remove_matching(is_orphan_temp)?;
        directory.sync()?;
        self.directory.remove_directory(&retired)?;
        self.directory.sync()
    }
}

struct VerifiedMembership {
    total_bytes: u64,
    blob_sizes: BTreeMap<String, u64>,
}

#[derive(Default)]
struct CommitAccounting {
    total_bytes: u64,
    blob_exists: bool,
}

impl LockedCollection {
    fn open(
        directory: Directory,
        name: &CollectionName,
        lock: HeldLock,
    ) -> Result<Self, EvidenceError> {
        let bytes = directory.read_required(MANIFEST, MAX_MANIFEST_BYTES)?;
        let mut manifest: CollectionManifest = decode_versioned(&bytes, MANIFEST)?;
        manifest
            .bind_extensions(&bytes)
            .map_err(|_| integrity(MANIFEST))?;
        if manifest.collection != *name
            || !(1..=MAX_TOTAL_BYTES).contains(&manifest.max_total_bytes)
            || !(1..=MAX_SNAPSHOTS).contains(&manifest.max_snapshots)
            || manifest.snapshots.len() > manifest.max_snapshots
            || manifest.snapshots.iter().any(|(id, entry)| {
                !SnapshotId::is_valid(id)
                    || !valid_digest(&entry.acquired_sha256)
                    || !valid_digest(&entry.projected_sha256)
                    || !valid_digest(&entry.record_sha256)
                    || entry.bytes_on_disk > manifest.max_total_bytes
            })
        {
            return Err(integrity(MANIFEST));
        }
        let blobs = directory.open_required("blobs")?;
        let snapshots = directory.open_required("snapshots")?;
        Ok(Self {
            directory,
            blobs,
            snapshots,
            manifest,
            _lock: lock,
        })
    }

    fn dirs(&self) -> Dirs<'_> {
        (&self.directory, &self.blobs, &self.snapshots)
    }

    pub fn manifest(&self) -> &CollectionManifest {
        &self.manifest
    }

    pub fn read_citation(
        &self,
        handle: &CitationHandle,
        verify_blob: bool,
    ) -> Result<CitationRead, EvidenceError> {
        if handle.collection != self.manifest.collection {
            return Err(EvidenceError::InvalidCitation(
                "citation refers to a different collection".into(),
            ));
        }
        let read = self.read_snapshot_and_projection(&handle.snapshot_id, verify_blob)?;
        let (range, unit) = handle.resolve_range(&read.projection, &read.record.units)?;
        Ok(CitationRead {
            unit: unit.cloned(),
            projection: read.projection,
            byte_range: range,
            record: read.record,
            integrity: read.integrity,
        })
    }

    pub fn read_snapshot_and_projection(
        &self,
        snapshot_id: &SnapshotId,
        verify_blob: bool,
    ) -> Result<SnapshotRead, EvidenceError> {
        let entry = self
            .manifest
            .snapshots
            .get(snapshot_id.as_str())
            .ok_or_else(|| EvidenceError::NotFound(snapshot_id.to_string()))?;
        let (record, projection) = self.read_record_and_projection(snapshot_id, entry)?;
        if verify_blob {
            self.verify_blob(&record.acquired_sha256, record.source_bytes)?;
        }
        Ok(SnapshotRead {
            record,
            projection,
            integrity: IntegrityReport {
                record_verified: true,
                projection_verified: true,
                unit_verified: true,
                blob_verified: verify_blob.then_some(true),
            },
        })
    }

    pub fn read_verified_blob(&self, digest: &str) -> Result<Vec<u8>, EvidenceError> {
        if !valid_digest(digest) {
            return Err(EvidenceError::InvalidInput("invalid blob SHA-256".into()));
        }
        let (id, entry) = self
            .manifest
            .snapshots
            .iter()
            .find(|(_, entry)| entry.acquired_sha256 == digest)
            .ok_or_else(|| EvidenceError::NotFound(digest.into()))?;
        let id = SnapshotId::parse(id).map_err(|_| integrity(MANIFEST))?;
        let record = self.read_record(&id, entry)?;
        self.read_snapshot_blob(&record)
    }

    fn record_source(
        &self,
        name: &str,
        entry: &ManifestSnapshotEntry,
    ) -> Result<RecordSource, EvidenceError> {
        let maximum = entry.bytes_on_disk.min(self.manifest.max_total_bytes);
        self.snapshots
            .inspect_required(name, maximum, |file, size| {
                if size <= MAX_RECORD_JSON_BYTES as u64 {
                    let bytes = crate::anchored_file::read_at_most(file, size, size + 1)?;
                    if bytes.len() as u64 != size {
                        return Err(integrity(name));
                    }
                    return Ok(RecordSource::Bounded(bytes));
                }
                let envelope = oversized_record_envelope(file, size, &entry.record_sha256, name)?;
                check_version::<SnapshotRecord>(envelope.schema_version, name)?;
                // Only unstructured v1 archives predate the serialized record cap.
                if envelope.schema_version != 1
                    || envelope.structure.is_some()
                    || entry.structure_sha256.is_some()
                {
                    return Err(integrity(name));
                }
                Ok(RecordSource::VerifiedLegacy(size))
            })
    }

    /// Cached summaries remain usable when a record is damaged, but
    /// must not hide a verified future-version record.
    pub(super) fn check_cached_version(
        &self,
        id: &SnapshotId,
        entry: &ManifestSnapshotEntry,
    ) -> Result<(), EvidenceError> {
        let name = record_filename(id);
        match self.record_source(&name, entry) {
            Err(error @ EvidenceError::UnsupportedSchemaVersion { .. }) => return Err(error),
            Ok(RecordSource::Bounded(bytes)) => {
                if let Err(unsupported) = peek_schema_version::<SnapshotRecord>(&bytes, &name) {
                    if sha256_hex(&bytes) == entry.record_sha256 {
                        return Err(unsupported);
                    }
                }
            }
            Ok(RecordSource::VerifiedLegacy(_)) => {}
            Err(_) => crate::work::checkpoint()?,
        }
        Ok(())
    }

    pub(super) fn read_record(
        &self,
        snapshot_id: &SnapshotId,
        entry: &ManifestSnapshotEntry,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let record_name = record_filename(snapshot_id);
        let encoded = match self.record_source(&record_name, entry)? {
            RecordSource::Bounded(bytes) => bytes,
            RecordSource::VerifiedLegacy(size) => self.snapshots.read_exact(&record_name, size)?,
        };
        if sha256_hex(&encoded) != entry.record_sha256 {
            return Err(integrity(&record_name));
        }
        let record: SnapshotRecord = decode_versioned(&encoded, &record_name)?;
        record.verify_identity(entry, &record_name)?;
        if record.snapshot_id != *snapshot_id
            || record.collection != self.manifest.collection
            || record.acquired_sha256 != entry.acquired_sha256
            || record.projected_sha256 != entry.projected_sha256
            || record.final_url != entry.final_url
            || record.captured_at_unix != entry.captured_at_unix
            || record.capture_seq != entry.capture_seq
            || entry.title.as_deref().is_some_and(|title| {
                record.title.as_deref().map(summary_title).as_deref() != Some(title)
            })
            || entry
                .unit_count
                .is_some_and(|count| count != record.units.len())
            || entry
                .origin_kind
                .is_some_and(|origin| origin != record.origin_kind)
            || record.source_bytes == 0
            || record.source_bytes > self.manifest.max_total_bytes
            || entry.bytes_on_disk.checked_sub(encoded.len() as u64) != Some(record.projected_bytes)
            || unit_index_sha256(&record.units) != record.unit_index_sha256
        {
            return Err(integrity(&record_name));
        }
        Ok(record)
    }

    fn read_record_and_projection(
        &self,
        snapshot_id: &SnapshotId,
        entry: &ManifestSnapshotEntry,
    ) -> Result<(SnapshotRecord, String), EvidenceError> {
        let record = self.read_record(snapshot_id, entry)?;
        let projection_name = projection_filename(snapshot_id);
        let bytes = self
            .snapshots
            .read_required(&projection_name, record.projected_bytes)?;
        if bytes.len() as u64 != record.projected_bytes
            || sha256_hex(&bytes) != record.projected_sha256
        {
            return Err(integrity(&projection_name));
        }
        let projection = String::from_utf8(bytes).map_err(|_| integrity(&projection_name))?;
        verify_partition(&projection, &record.units)?;
        if let Some(structure) = &record.structure {
            structure
                .index
                .validate(&projection)
                .map_err(|_| integrity(&projection_name))?;
        }
        Ok((record, projection))
    }

    pub(super) fn read_snapshot_blob(
        &self,
        record: &SnapshotRecord,
    ) -> Result<Vec<u8>, EvidenceError> {
        let filename = blob_filename(&record.acquired_sha256);
        let bytes = self.blobs.read_exact(&filename, record.source_bytes)?;
        if sha256_hex(&bytes) != record.acquired_sha256 {
            return Err(integrity(&filename));
        }
        Ok(bytes)
    }

    fn verify_blob(&self, digest: &str, size: u64) -> Result<(), EvidenceError> {
        self.blobs
            .verify_sha256_exact(&blob_filename(digest), size, digest)
    }

    fn visit_orphans(
        &self,
        mut visit: impl FnMut(&str, &Directory, &str) -> Result<(), EvidenceError>,
    ) -> Result<(), EvidenceError> {
        let mut scan = |dir: &Directory, prefix: &str, matches: &dyn Fn(&str) -> bool| {
            dir.try_for_each_name(|name| {
                if matches(name) {
                    visit(prefix, dir, name)?;
                }
                Ok(())
            })
        };
        scan(&self.directory, "", &is_orphan_temp)?;
        scan(&self.snapshots, "snapshots/", &|n| {
            is_orphan_snapshot(n, &self.manifest)
        })?;
        let live: HashSet<_> = self
            .manifest
            .snapshots
            .values()
            .map(|e| &*e.acquired_sha256)
            .collect();
        scan(&self.blobs, "blobs/", &|n| {
            is_orphan_blob(n, |d| live.contains(d))
        })
    }

    pub(super) fn check_write_preflight(&self) -> Result<(), EvidenceError> {
        if self.directory.exists(INTENT)? {
            // A writer under the exclusive lock will resolve the journal.
            return Ok(());
        }
        self.require_no_unlisted()
    }

    fn require_no_unlisted(&self) -> Result<(), EvidenceError> {
        self.visit_orphans(|_, _, name| {
            if is_orphan_temp(name) {
                return Ok(());
            }
            Err(integrity(&format!(
                "unlisted evidence files preserved. Preview local recovery with `pleb evidence recover {}`",
                self.manifest.collection
            )))
        })
    }

    /// Called only while holding the exclusive collection lock. A manifest
    /// counter can be repaired only after membership is no longer ambiguous.
    fn prepare_mutation(&self, repair_counter: bool) -> Result<VerifiedMembership, EvidenceError> {
        let verified = self.verify_membership()?;
        Transaction::replay(self.dirs(), &self.manifest)?;
        self.require_no_unlisted()?;
        if !repair_counter && verified.total_bytes != self.manifest.total_bytes {
            return Err(integrity(&format!(
                "manifest total_bytes {} does not match verified bytes {}",
                self.manifest.total_bytes, verified.total_bytes
            )));
        }
        remove_temps(self.dirs())?;
        Ok(verified)
    }

    fn publish_change(
        &self,
        operation: Operation,
        files: Vec<FileClaim>,
    ) -> Result<(), EvidenceError> {
        let encoded = encode_manifest(&self.manifest)?;
        let txn = Transaction::begin(
            &self.directory,
            &self.manifest.collection,
            operation,
            &encoded,
            files,
        )?;
        self.directory.replace(MANIFEST, &encoded)?;
        checkpoint(Stage::Manifest)?;
        if operation == Operation::Remove {
            txn.remove_files(self.dirs(), &self.manifest)?;
        }
        Transaction::finish(&self.directory)
    }

    fn walk_membership(
        &self,
        mut issues: Option<&mut Vec<VerifyIssue>>,
    ) -> Result<(u64, BTreeMap<String, u64>, usize, usize), EvidenceError> {
        let strict = issues.is_none();
        let mut record = |snapshot_id: Option<&str>, error: EvidenceError| {
            let Some(list) = issues.as_deref_mut() else {
                return Err(error);
            };
            list.push(VerifyIssue::from_error(snapshot_id, &error));
            Ok(())
        };
        let (mut blob_sizes, mut total_bytes) = (BTreeMap::new(), 0u64);
        let (mut snapshots_checked, mut blobs_verified) = (0usize, 0usize);
        for (id, entry) in &self.manifest.snapshots {
            snapshots_checked += 1;
            let Ok(snapshot_id) = SnapshotId::parse(id) else {
                record(
                    Some(id),
                    integrity(&format!("invalid snapshot id in manifest: {id}")),
                )?;
                continue;
            };
            let (rec, _) = match self.read_record_and_projection(&snapshot_id, entry) {
                Ok(pair) => pair,
                Err(error) => {
                    record(Some(id), error)?;
                    continue;
                }
            };
            total_bytes = total_bytes.saturating_add(entry.bytes_on_disk);
            match blob_sizes.entry(rec.acquired_sha256) {
                Entry::Occupied(b) if *b.get() != rec.source_bytes => {
                    let msg = format!("blob size conflict for {}", blob_filename(b.key()));
                    record(Some(id), integrity(&msg))?;
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(b) => match self.verify_blob(b.key(), rec.source_bytes) {
                    Ok(()) => {
                        blobs_verified += 1;
                        total_bytes = total_bytes.saturating_add(rec.source_bytes);
                        b.insert(rec.source_bytes);
                    }
                    Err(error) => record(Some(id), error)?,
                },
            }
            if strict && total_bytes > self.manifest.max_total_bytes {
                return Err(integrity("committed members exceed the collection budget"));
            }
        }
        Ok((total_bytes, blob_sizes, snapshots_checked, blobs_verified))
    }

    pub(super) fn verify_offline(&self) -> CollectionVerifyReport {
        let mut issues = Vec::new();
        let (computed, _, snapshots_checked, blobs_verified) = self
            .walk_membership(Some(&mut issues))
            .expect("diagnostic verification collects all errors");
        let no_issues = issues.is_empty();
        let mut push_integrity = |msg: String| {
            issues.push(VerifyIssue::from_error(None, &integrity(&msg)));
        };
        if no_issues && computed != self.manifest.total_bytes {
            push_integrity(format!(
                "manifest total_bytes {} does not match verified bytes {computed}",
                self.manifest.total_bytes
            ));
        }
        if computed > self.manifest.max_total_bytes {
            push_integrity(format!(
                "verified bytes {computed} exceed collection budget {}",
                self.manifest.max_total_bytes
            ));
        }
        let mut orphan_files = Vec::new();
        if let Err(error) = self.visit_orphans(|prefix, _, name| {
            orphan_files.push(format!("{prefix}{name}"));
            Ok(())
        }) {
            issues.push(VerifyIssue::from_error(None, &error));
            orphan_files.clear();
        }
        orphan_files.sort();
        CollectionVerifyReport {
            collection: self.manifest.collection.clone(),
            ok: issues.is_empty(),
            schema_version: Some(self.manifest.schema_version.into()),
            snapshots_checked,
            blobs_verified,
            total_bytes: self.manifest.total_bytes,
            orphan_files,
            issues,
        }
    }

    fn verify_membership(&self) -> Result<VerifiedMembership, EvidenceError> {
        let (total_bytes, blob_sizes, _, _) = self.walk_membership(None)?;
        Ok(VerifiedMembership {
            total_bytes,
            blob_sizes,
        })
    }

    fn write_manifest(&self) -> Result<(), EvidenceError> {
        self.directory
            .replace(MANIFEST, &encode_manifest(&self.manifest)?)
    }
}

fn is_orphan_temp(name: &str) -> bool {
    name.starts_with(".tmp-")
}

fn is_orphan_snapshot(name: &str, manifest: &CollectionManifest) -> bool {
    is_orphan_temp(name)
        || snapshot_stem(name).is_some_and(|id| !manifest.snapshots.contains_key(id))
}

fn is_orphan_blob(name: &str, is_live: impl FnOnce(&str) -> bool) -> bool {
    is_orphan_temp(name)
        || name
            .strip_suffix(".blob")
            .is_some_and(|digest| valid_digest(digest) && !is_live(digest))
}

fn record_size_error(error: serde_json::Error) -> EvidenceError {
    if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
        EvidenceError::BudgetExceeded("snapshot record byte limit".into())
    } else {
        io::Error::other(error).into()
    }
}

struct RecordWriter {
    remaining: usize,
    bytes: Option<Vec<u8>>,
}

impl io::Write for RecordWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self.remaining.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::FileTooLarge, "snapshot record byte limit")
        })?;
        if let Some(output) = &mut self.bytes {
            output.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_record_size(variable_fields: &impl Serialize) -> Result<(), EvidenceError> {
    // Reserve room for the field names, fixed-size identifiers, digests,
    // timestamps, byte counts, and canonical extraction options.
    const RECORD_OVERHEAD: usize = 2_048;
    let mut writer = RecordWriter {
        remaining: MAX_RECORD_JSON_BYTES - RECORD_OVERHEAD,
        bytes: None,
    };
    serde_json::to_writer(&mut writer, variable_fields).map_err(record_size_error)
}

fn record_encoded_len(record: &SnapshotRecord) -> Result<usize, EvidenceError> {
    let mut writer = RecordWriter {
        remaining: MAX_RECORD_JSON_BYTES,
        bytes: None,
    };
    serde_json::to_writer(&mut writer, record).map_err(record_size_error)?;
    Ok(MAX_RECORD_JSON_BYTES - writer.remaining)
}

fn encode_record(record: &SnapshotRecord) -> Result<Vec<u8>, EvidenceError> {
    let mut writer = RecordWriter {
        remaining: MAX_RECORD_JSON_BYTES,
        bytes: Some(Vec::new()),
    };
    serde_json::to_writer(&mut writer, record).map_err(record_size_error)?;
    Ok(writer.bytes.expect("record encoder collects bytes"))
}

fn encode_manifest(manifest: &CollectionManifest) -> Result<Vec<u8>, EvidenceError> {
    let encoded = json_bytes(manifest)?;
    if encoded.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(EvidenceError::BudgetExceeded("manifest byte limit".into()));
    }
    Ok(encoded)
}

fn collection_names(directory: &Directory) -> Result<Vec<CollectionName>, EvidenceError> {
    let mut names = Vec::new();
    directory.try_for_each_name(|name| {
        if let Ok(parsed) = CollectionName::parse(name) {
            names.push(parsed);
        }
        Ok(())
    })?;
    names.sort();
    Ok(names)
}

pub(super) fn summary_title(title: &str) -> String {
    title[..title.floor_char_boundary(256)].to_owned()
}

pub(super) fn snapshot_provenance(record: &SnapshotRecord) -> Result<Vec<u8>, EvidenceError> {
    let mut identity = json_bytes(&(
        &record.collection,
        &record.origin_kind,
        &record.requested_url,
        &record.final_url,
        &record.representation_url,
        record.status_code,
        &record.content_type,
        &record.strategy,
        &record.recipe,
        &record.extractor_version,
        record.captured_at_unix,
        &record.acquired_sha256,
        &record.projected_sha256,
        &record.unit_index_sha256,
    ))?;
    // Preserve v1 identity bytes exactly, including the absence of a suffix.
    if let Some(structure) = &record.structure {
        identity.extend_from_slice(b"\0pleb-snapshot-v2\0");
        identity.extend_from_slice(structure.sha256.as_bytes());
    }
    Ok(identity)
}

fn record_filename(id: &SnapshotId) -> String {
    format!("{id}.json")
}

fn projection_filename(id: &SnapshotId) -> String {
    format!("{id}.md")
}

fn blob_filename(digest: &str) -> String {
    format!("{digest}.blob")
}

fn retired_name(name: &CollectionName, operation: &str) -> String {
    format!(".tmp-{operation}-{name}")
}

fn integrity(path: &str) -> EvidenceError {
    EvidenceError::IntegrityMismatch(path.into())
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>, EvidenceError> {
    serde_json::to_vec(value).map_err(|error| io::Error::other(error).into())
}

fn decode_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    path: &str,
) -> Result<T, EvidenceError> {
    serde_json::from_slice(bytes).map_err(|error| integrity(&format!("{path}: {error}")))
}
