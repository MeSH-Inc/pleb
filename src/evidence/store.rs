mod directory;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use self::directory::{Directory, Lock};
use super::citation::valid_digest;
use super::index::verify_partition;
use super::ops::CollectionSummary;
use super::{
    current_extractor_version, index_projection, unit_index_sha256, CanonicalExtractOptions,
    CitationHandle, CollectionName, EvidenceError, IntegrityReport, McpAccess, OriginKind,
    PassageUnit, SnapshotId,
};
use crate::fetch::{
    sha256_hex, AcquiredRepresentation, ContentOutcome, ProjectedRepresentation, ProjectionRecipe,
};

pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_MAX_SNAPSHOTS: usize = 2_048;
pub const MAX_SNAPSHOTS: usize = 16_384;
const SCHEMA_VERSION: u32 = 1;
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
}

impl CollectionManifest {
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
            schema_version: SCHEMA_VERSION,
            collection: name.clone(),
            mcp_access,
            max_total_bytes,
            max_snapshots,
            total_bytes: 0,
            snapshots: BTreeMap::new(),
        })
    }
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
    SCHEMA_VERSION
}

#[derive(Deserialize)]
struct SchemaVersionPeek {
    schema_version: Option<u32>,
}

fn decode_versioned<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    target: &str,
    schema_version: impl FnOnce(&T) -> u32,
) -> Result<T, EvidenceError> {
    match serde_json::from_slice::<T>(bytes) {
        Ok(value) => {
            let found = schema_version(&value);
            if found != SCHEMA_VERSION {
                return Err(EvidenceError::UnsupportedSchemaVersion {
                    target: target.into(),
                    found,
                    supported: SCHEMA_VERSION,
                });
            }
            Ok(value)
        }
        Err(error) => {
            peek_schema_version(bytes, target)?;
            Err(integrity(&format!("{target}: {error}")))
        }
    }
}

fn peek_schema_version(bytes: &[u8], target: &str) -> Result<(), EvidenceError> {
    if let Ok(SchemaVersionPeek {
        schema_version: Some(found),
    }) = serde_json::from_slice::<SchemaVersionPeek>(bytes)
    {
        if found != SCHEMA_VERSION {
            return Err(EvidenceError::UnsupportedSchemaVersion {
                target: target.into(),
                found,
                supported: SCHEMA_VERSION,
            });
        }
    }
    Ok(())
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
    pub units: Vec<PassageUnit>,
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
        ))?;
        Ok(SnapshotRecord {
            schema_version: SCHEMA_VERSION,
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
            units,
        })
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
    _lock: Lock,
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
    ) -> Result<Option<Lock>, EvidenceError> {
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
            let verified = collection.verify_membership()?;
            collection.collect_orphans(&verified.blob_sizes)?;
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
        directory.replace(MANIFEST, &encode_manifest(&manifest)?)?;
        self.publish_collection(&manifest)?;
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
            let accounting = if collection.has_orphans()? {
                let verified = collection.verify_membership()?;
                CommitAccounting {
                    total_bytes: verified.total_bytes,
                    blob_exists: verified.blob_sizes.contains_key(&record.acquired_sha256),
                    orphan_live_blobs: Some(verified.blob_sizes),
                }
            } else {
                if collection.manifest.total_bytes > collection.manifest.max_total_bytes {
                    return Err(integrity("committed members exceed the collection budget"));
                }
                let blob_exists = collection
                    .manifest
                    .snapshots
                    .values()
                    .any(|entry| entry.acquired_sha256 == record.acquired_sha256);
                if blob_exists {
                    collection.verify_blob(&record.acquired_sha256, record.source_bytes)?;
                }
                CommitAccounting {
                    total_bytes: collection.manifest.total_bytes,
                    blob_exists,
                    orphan_live_blobs: None,
                }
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
        directories: Option<(&Directory, &Directory, &Directory)>,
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
        let provenance = json_bytes(&(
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
        manifest.snapshots.insert(
            record.snapshot_id.to_string(),
            ManifestSnapshotEntry {
                acquired_sha256: record.acquired_sha256.clone(),
                record_sha256: sha256_hex(&encoded),
                projected_sha256: record.projected_sha256.clone(),
                bytes_on_disk,
                captured_at_unix: record.captured_at_unix,
                final_url: record.final_url.clone(),
                title: record.title.as_deref().map(summary_title),
                unit_count: Some(record.units.len()),
                origin_kind: Some(record.origin_kind),
            },
        );
        manifest.total_bytes = total_bytes;
        let encoded_manifest = encode_manifest(manifest)?;

        let prepared;
        let (directory, blobs, snapshots) = if let Some((directory, blobs, snapshots)) = directories
        {
            if let Some(live_blobs) = &accounting.orphan_live_blobs {
                collect_orphans(directory, blobs, snapshots, manifest, live_blobs)?;
            }
            (directory, blobs, snapshots)
        } else {
            prepared = self.prepare_collection(name)?;
            (&prepared.0, &prepared.1, &prepared.2)
        };
        // Reserve the sequence durably before publishing files. The lock inode and
        // high-water mark both survive collection deletion.
        self.locks
            .replace(&sequence_name, &sequence.to_be_bytes())?;
        if blob_is_new {
            blobs.publish(&blob_filename(&record.acquired_sha256), params.raw_bytes)?;
            blobs.sync()?;
        }
        snapshots.publish(
            &projection_filename(&record.snapshot_id),
            projection.as_bytes(),
        )?;
        snapshots.publish(&record_filename(&record.snapshot_id), &encoded)?;
        snapshots.sync()?;
        directory.replace(MANIFEST, &encoded_manifest)?;
        if directories.is_none() {
            self.publish_collection(manifest)?;
        }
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
        let verified = if collection.has_orphans()? {
            let v = collection.verify_membership()?;
            collection.collect_orphans(&v.blob_sizes)?;
            Some(v)
        } else {
            None
        };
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
        let base_total_bytes = verified
            .as_ref()
            .map_or(collection.manifest.total_bytes, |v| v.total_bytes);
        let blob_bytes = if unreferenced {
            if let Some(v) = verified.as_ref() {
                v.blob_sizes[&removed.acquired_sha256]
            } else {
                collection.read_record(snapshot_id, &removed)?.source_bytes
            }
        } else {
            0
        };
        collection.manifest.total_bytes = base_total_bytes
            .saturating_sub(removed.bytes_on_disk)
            .saturating_sub(blob_bytes);
        collection.write_manifest()?;
        collection.snapshots.unlink(&record_filename(snapshot_id))?;
        collection
            .snapshots
            .unlink(&projection_filename(snapshot_id))?;
        collection.snapshots.sync()?;
        if unreferenced {
            collection
                .blobs
                .unlink(&blob_filename(&removed.acquired_sha256))?;
            collection.blobs.sync()?;
        }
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
        let _lock = self.collection_lock(name, true)?;
        drop(dir);
        self.clear_retired_collection(name, "delete")?;
        self.directory
            .rename(name.as_str(), &retired_name(name, "delete"))?;
        self.set_exposure(name, McpAccess::None)?;
        self.clear_retired_collection(name, "delete")
    }

    fn collection_lock(
        &self,
        name: &CollectionName,
        exclusive: bool,
    ) -> Result<Lock, EvidenceError> {
        self.locks.lock(&format!("{name}.lock"), exclusive)
    }

    fn create_collection_lock(&self, name: &CollectionName) -> Result<Lock, EvidenceError> {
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
        directory.unlink_if_present(MANIFEST)?;
        directory.sync()?;
        for subdirectory in ["snapshots", "blobs"] {
            if let Some(entries) = directory.open_optional(subdirectory)? {
                for file in entries.names()? {
                    entries.unlink(&file)?;
                }
                entries.sync()?;
                directory.remove_directory(subdirectory)?;
            }
        }
        for file in directory.names()? {
            if file.starts_with(".tmp-") {
                directory.unlink(&file)?;
            }
        }
        directory.sync()?;
        self.directory.remove_directory(&retired)?;
        self.directory.sync()
    }
}

#[derive(Default)]
struct VerifiedMembership {
    total_bytes: u64,
    blob_sizes: BTreeMap<String, u64>,
}

#[derive(Default)]
struct CommitAccounting {
    total_bytes: u64,
    blob_exists: bool,
    orphan_live_blobs: Option<BTreeMap<String, u64>>,
}

impl LockedCollection {
    fn open(
        directory: Directory,
        name: &CollectionName,
        lock: Lock,
    ) -> Result<Self, EvidenceError> {
        let bytes = directory.read_required(MANIFEST, MAX_MANIFEST_BYTES)?;
        let manifest: CollectionManifest =
            decode_versioned(&bytes, MANIFEST, |m: &CollectionManifest| m.schema_version)?;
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

    pub(super) fn read_record(
        &self,
        snapshot_id: &SnapshotId,
        entry: &ManifestSnapshotEntry,
    ) -> Result<SnapshotRecord, EvidenceError> {
        let record_name = record_filename(snapshot_id);
        let encoded = self.snapshots.read_required(
            &record_name,
            entry.bytes_on_disk.min(self.manifest.max_total_bytes),
        )?;
        if sha256_hex(&encoded) != entry.record_sha256 {
            return Err(integrity(&record_name));
        }
        let record: SnapshotRecord =
            decode_versioned(&encoded, &record_name, |r: &SnapshotRecord| {
                r.schema_version
            })?;
        if record.snapshot_id != *snapshot_id
            || record.collection != self.manifest.collection
            || record.acquired_sha256 != entry.acquired_sha256
            || record.projected_sha256 != entry.projected_sha256
            || record.final_url != entry.final_url
            || record.captured_at_unix != entry.captured_at_unix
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
        Ok((record, projection))
    }

    pub(super) fn read_snapshot_blob(
        &self,
        record: &SnapshotRecord,
    ) -> Result<Vec<u8>, EvidenceError> {
        self.read_exact_blob(&record.acquired_sha256, record.source_bytes)
    }

    fn read_exact_blob(&self, digest: &str, size: u64) -> Result<Vec<u8>, EvidenceError> {
        let filename = blob_filename(digest);
        let bytes = self.blobs.read_exact(&filename, size)?;
        if sha256_hex(&bytes) != digest {
            return Err(integrity(&filename));
        }
        Ok(bytes)
    }

    fn verify_blob(&self, digest: &str, size: u64) -> Result<(), EvidenceError> {
        self.blobs
            .verify_sha256_exact(&blob_filename(digest), size, digest)
    }

    fn has_orphans(&self) -> Result<bool, EvidenceError> {
        let mut found = false;
        self.directory.try_for_each_name(|name| {
            found |= is_orphan_temp(name);
            Ok(())
        })?;
        if found {
            return Ok(true);
        }
        self.snapshots.try_for_each_name(|name| {
            found |= is_orphan_snapshot(name, &self.manifest);
            Ok(())
        })?;
        if found {
            return Ok(true);
        }
        let live_blobs: std::collections::HashSet<&str> = self
            .manifest
            .snapshots
            .values()
            .map(|entry| entry.acquired_sha256.as_str())
            .collect();
        self.blobs.try_for_each_name(|name| {
            found |= is_orphan_blob(name, |digest| live_blobs.contains(digest));
            Ok(())
        })?;
        Ok(found)
    }

    pub(super) fn list_orphan_files(&self) -> Result<Vec<String>, EvidenceError> {
        let mut orphans = Vec::new();
        self.directory.try_for_each_name(|name| {
            if is_orphan_temp(name) {
                orphans.push(name.to_owned());
            }
            Ok(())
        })?;
        self.snapshots.try_for_each_name(|name| {
            if is_orphan_snapshot(name, &self.manifest) {
                orphans.push(format!("snapshots/{name}"));
            }
            Ok(())
        })?;
        let live_blobs: std::collections::HashSet<&str> = self
            .manifest
            .snapshots
            .values()
            .map(|entry| entry.acquired_sha256.as_str())
            .collect();
        self.blobs.try_for_each_name(|name| {
            if is_orphan_blob(name, |digest| live_blobs.contains(digest)) {
                orphans.push(format!("blobs/{name}"));
            }
            Ok(())
        })?;
        orphans.sort();
        Ok(orphans)
    }

    pub(super) fn verify_offline(&self) -> super::ops::CollectionVerifyReport {
        use super::ops::{CollectionVerifyReport, VerifyIssue};

        let mut issues = Vec::new();
        let mut blob_sizes: BTreeMap<String, u64> = BTreeMap::new();
        let mut computed_total_bytes = 0u64;
        let mut snapshots_checked = 0usize;
        let mut blobs_verified = 0usize;

        for (id, entry) in &self.manifest.snapshots {
            snapshots_checked += 1;
            let snapshot_id = match SnapshotId::parse(id) {
                Ok(parsed) => parsed,
                Err(_) => {
                    issues.push(VerifyIssue {
                        snapshot_id: Some(id.clone()),
                        kind: "integrity_mismatch".into(),
                        detail: format!("invalid snapshot id in manifest: {id}"),
                    });
                    continue;
                }
            };
            let record = match self.read_record_and_projection(&snapshot_id, entry) {
                Ok((record, _)) => record,
                Err(error) => {
                    issues.push(VerifyIssue {
                        snapshot_id: Some(id.clone()),
                        kind: error.kind().into(),
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            computed_total_bytes = computed_total_bytes.saturating_add(entry.bytes_on_disk);
            match blob_sizes.entry(record.acquired_sha256.clone()) {
                std::collections::btree_map::Entry::Occupied(existing) => {
                    if *existing.get() != record.source_bytes {
                        issues.push(VerifyIssue {
                            snapshot_id: Some(id.clone()),
                            kind: "integrity_mismatch".into(),
                            detail: format!(
                                "blob size conflict for {}",
                                blob_filename(existing.key())
                            ),
                        });
                    }
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    match self.verify_blob(&record.acquired_sha256, record.source_bytes) {
                        Ok(()) => {
                            blobs_verified += 1;
                            computed_total_bytes =
                                computed_total_bytes.saturating_add(record.source_bytes);
                            slot.insert(record.source_bytes);
                        }
                        Err(error) => {
                            issues.push(VerifyIssue {
                                snapshot_id: Some(id.clone()),
                                kind: error.kind().into(),
                                detail: error.to_string(),
                            });
                        }
                    }
                }
            }
        }

        if issues.is_empty() && computed_total_bytes != self.manifest.total_bytes {
            issues.push(VerifyIssue {
                snapshot_id: None,
                kind: "integrity_mismatch".into(),
                detail: format!(
                    "manifest total_bytes {} does not match verified bytes {}",
                    self.manifest.total_bytes, computed_total_bytes
                ),
            });
        }
        if computed_total_bytes > self.manifest.max_total_bytes {
            issues.push(VerifyIssue {
                snapshot_id: None,
                kind: "integrity_mismatch".into(),
                detail: format!(
                    "verified bytes {} exceed collection budget {}",
                    computed_total_bytes, self.manifest.max_total_bytes
                ),
            });
        }

        let orphan_files = match self.list_orphan_files() {
            Ok(files) => files,
            Err(error) => {
                issues.push(VerifyIssue {
                    snapshot_id: None,
                    kind: error.kind().into(),
                    detail: error.to_string(),
                });
                Vec::new()
            }
        };

        CollectionVerifyReport {
            collection: self.manifest.collection.clone(),
            ok: issues.is_empty(),
            schema_version: Some(self.manifest.schema_version),
            snapshots_checked,
            blobs_verified,
            total_bytes: self.manifest.total_bytes,
            orphan_files,
            issues,
        }
    }

    fn verify_membership(&self) -> Result<VerifiedMembership, EvidenceError> {
        let mut blob_sizes = BTreeMap::new();
        let mut total_bytes = 0u64;
        for (id, entry) in &self.manifest.snapshots {
            let id = SnapshotId::parse(id).map_err(|_| integrity(MANIFEST))?;
            let (record, _) = self.read_record_and_projection(&id, entry)?;
            total_bytes += entry.bytes_on_disk;
            match blob_sizes.entry(record.acquired_sha256) {
                std::collections::btree_map::Entry::Occupied(blob)
                    if *blob.get() != record.source_bytes =>
                {
                    return Err(integrity(&blob_filename(blob.key())));
                }
                std::collections::btree_map::Entry::Occupied(_) => {}
                std::collections::btree_map::Entry::Vacant(blob) => {
                    self.verify_blob(blob.key(), record.source_bytes)?;
                    total_bytes += record.source_bytes;
                    blob.insert(record.source_bytes);
                }
            }
            if total_bytes > self.manifest.max_total_bytes {
                return Err(integrity("committed members exceed the collection budget"));
            }
        }
        Ok(VerifiedMembership {
            total_bytes,
            blob_sizes,
        })
    }

    fn collect_orphans(&self, blobs: &BTreeMap<String, u64>) -> Result<(), EvidenceError> {
        collect_orphans(
            &self.directory,
            &self.blobs,
            &self.snapshots,
            &self.manifest,
            blobs,
        )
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
        || [".json", ".md"].into_iter().any(|suffix| {
            name.strip_suffix(suffix)
                .is_some_and(|id| SnapshotId::is_valid(id) && !manifest.snapshots.contains_key(id))
        })
}

fn is_orphan_blob(name: &str, is_live: impl FnOnce(&str) -> bool) -> bool {
    is_orphan_temp(name)
        || name
            .strip_suffix(".blob")
            .is_some_and(|digest| valid_digest(digest) && !is_live(digest))
}

fn collect_orphans(
    directory: &Directory,
    blobs: &Directory,
    snapshots: &Directory,
    manifest: &CollectionManifest,
    live_blobs: &BTreeMap<String, u64>,
) -> Result<(), EvidenceError> {
    // A previous writer may have exited between renaming the manifest and
    // syncing this directory. Persist the observed manifest before unlinking.
    directory.sync()?;
    snapshots.remove_matching(|name| is_orphan_snapshot(name, manifest))?;
    blobs.remove_matching(|name| is_orphan_blob(name, |digest| live_blobs.contains_key(digest)))?;
    directory.remove_matching(is_orphan_temp)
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
