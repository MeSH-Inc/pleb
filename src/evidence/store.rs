mod directory;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use self::directory::{Directory, Lock};
use super::citation::valid_digest;
use super::index::verify_partition;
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
// The serialized entries are smaller than their billed records. Reserve space
// for the manifest header independently of the collection's data budget.
const MAX_MANIFEST_BYTES: u64 = MAX_TOTAL_BYTES + 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSnapshotEntry {
    pub acquired_sha256: String,
    pub record_sha256: String,
    pub projected_sha256: String,
    /// Bytes of the record and projection. Blob bytes are counted once in total_bytes.
    pub bytes_on_disk: u64,
    pub captured_at_unix: u64,
    pub final_url: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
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
    pub fn public_http(
        acquired: &'input AcquiredRepresentation,
        projected: &'input ProjectedRepresentation,
    ) -> Self {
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
        }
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
    pub passage: String,
    pub unit: Option<PassageUnit>,
    pub byte_range: std::ops::Range<usize>,
    pub integrity: IntegrityReport,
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
    /// Open the evidence store beneath an existing private runtime state directory.
    pub fn new(state_dir: &Path) -> Result<Self, EvidenceError> {
        let state = Directory::open_state(state_dir)?;
        let directory = state.open_or_create("evidence")?;
        let locks = directory.open_or_create(".locks")?;
        Ok(Self { directory, locks })
    }

    pub fn init_collection(
        &self,
        name: &CollectionName,
        max_total_bytes: u64,
        max_snapshots: usize,
        mcp_access: McpAccess,
    ) -> Result<CollectionManifest, EvidenceError> {
        if !(1..=MAX_TOTAL_BYTES).contains(&max_total_bytes)
            || !(1..=MAX_SNAPSHOTS).contains(&max_snapshots)
        {
            return Err(EvidenceError::InvalidInput(
                "collection budget is out of range".into(),
            ));
        }
        let _registry = self.locks.lock(REGISTRY_LOCK, true)?;
        let lock = self.collection_lock(name, true)?;
        if let Some(directory) = self.directory.open_optional(name.as_str())? {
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
            return Ok(collection.manifest);
        }
        self.clear_retired_collection(name, "delete")?;
        self.clear_retired_collection(name, "init")?;
        let manifest = CollectionManifest {
            schema_version: SCHEMA_VERSION,
            collection: name.clone(),
            mcp_access,
            max_total_bytes,
            max_snapshots,
            total_bytes: 0,
            snapshots: BTreeMap::new(),
        };
        let temporary = retired_name(name, "init");
        let directory = self.directory.create(&temporary)?;
        directory.create("blobs")?;
        directory.create("snapshots")?;
        directory.replace(MANIFEST, &json_bytes(&manifest)?)?;
        self.directory.rename(&temporary, name.as_str())?;
        Ok(manifest)
    }

    pub fn lock_collection(
        &self,
        name: &CollectionName,
    ) -> Result<LockedCollection, EvidenceError> {
        self.open_collection(name, false)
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
        let mut collection = self.open_collection(name, true)?;
        let verified = collection.verify_membership()?;
        let projection = &params.projected.document.content;
        let units = index_projection(projection, &params.projected.units_hint)?;
        let mut record = SnapshotRecord {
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
            acquired_sha256: sha256_hex(params.raw_bytes),
            source_bytes: params.raw_bytes.len() as u64,
            projected_sha256: sha256_hex(projection.as_bytes()),
            projected_bytes: projection.len() as u64,
            unit_index_sha256: unit_index_sha256(&units),
            extractor_version: current_extractor_version(),
            extract_options: CanonicalExtractOptions::canonical(),
            recipe: params.recipe.clone(),
            captured_at_unix: crate::policy::page_cache::now_unix_secs(),
            units,
        };
        let sequence_name = format!("{name}.sequence");
        let mut sequence = match self.locks.read_optional(&sequence_name, 8)? {
            Some(bytes) => {
                u64::from_be_bytes(bytes.try_into().map_err(|_| integrity(&sequence_name))?)
            }
            None if collection.manifest.snapshots.is_empty() => 0,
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
            if !collection
                .manifest
                .snapshots
                .contains_key(candidate.as_str())
                && !collection.snapshots.exists(&record_filename(&candidate))?
                && !collection
                    .snapshots
                    .exists(&projection_filename(&candidate))?
            {
                record.snapshot_id = candidate;
                break;
            }
        }
        let encoded = json_bytes(&record)?;
        let blob_is_new = !verified.blob_sizes.contains_key(&record.acquired_sha256);
        let bytes_on_disk = encoded.len() as u64 + record.projected_bytes;
        let total_bytes = verified
            .total_bytes
            .checked_add(bytes_on_disk)
            .and_then(|total| total.checked_add(if blob_is_new { record.source_bytes } else { 0 }))
            .filter(|total| *total <= collection.manifest.max_total_bytes)
            .ok_or_else(|| EvidenceError::BudgetExceeded("collection byte limit".into()))?;
        if collection.manifest.snapshots.len() >= collection.manifest.max_snapshots {
            return Err(EvidenceError::BudgetExceeded(
                "collection snapshot limit".into(),
            ));
        }
        collection.manifest.snapshots.insert(
            record.snapshot_id.to_string(),
            ManifestSnapshotEntry {
                acquired_sha256: record.acquired_sha256.clone(),
                record_sha256: sha256_hex(&encoded),
                projected_sha256: record.projected_sha256.clone(),
                bytes_on_disk,
                captured_at_unix: record.captured_at_unix,
                final_url: record.final_url.clone(),
            },
        );
        collection.manifest.total_bytes = total_bytes;
        let manifest = collection.encode_manifest()?;

        collection.collect_orphans(&verified.blob_sizes)?;
        // Reserve the sequence durably before publishing files. The lock inode and
        // high-water mark both survive collection deletion.
        self.locks
            .replace(&sequence_name, &sequence.to_be_bytes())?;
        if blob_is_new {
            collection
                .blobs
                .publish(&blob_filename(&record.acquired_sha256), params.raw_bytes)?;
            collection.blobs.sync()?;
        }
        collection.snapshots.publish(
            &projection_filename(&record.snapshot_id),
            projection.as_bytes(),
        )?;
        collection
            .snapshots
            .publish(&record_filename(&record.snapshot_id), &encoded)?;
        collection.snapshots.sync()?;
        collection.directory.replace(MANIFEST, &manifest)?;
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

    pub fn list_collections(&self) -> Result<Vec<CollectionManifest>, EvidenceError> {
        let _registry = self.locks.lock(REGISTRY_LOCK, false)?;
        self.directory
            .names()?
            .iter()
            .filter_map(|name| CollectionName::parse(name).ok())
            .map(|name| {
                self.lock_collection(&name)
                    .map(|collection| collection.manifest)
            })
            .collect()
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
    ) -> Result<(), EvidenceError> {
        let mut collection = self.open_collection(name, true)?;
        let verified = collection.verify_membership()?;
        collection.collect_orphans(&verified.blob_sizes)?;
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
        collection.manifest.total_bytes = verified.total_bytes - removed.bytes_on_disk;
        if unreferenced {
            collection.manifest.total_bytes -= verified.blob_sizes[&removed.acquired_sha256];
        }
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
        Ok(())
    }

    pub fn delete_collection(&self, name: &CollectionName) -> Result<(), EvidenceError> {
        let _registry = self.locks.lock(REGISTRY_LOCK, true)?;
        let collection = self.open_collection(name, true)?;
        let verified = collection.verify_membership()?;
        collection.collect_orphans(&verified.blob_sizes)?;
        self.clear_retired_collection(name, "delete")?;
        self.directory
            .rename(name.as_str(), &retired_name(name, "delete"))?;
        self.clear_retired_collection(name, "delete")
    }

    fn collection_lock(
        &self,
        name: &CollectionName,
        exclusive: bool,
    ) -> Result<Lock, EvidenceError> {
        self.locks.lock(&format!("{name}.lock"), exclusive)
    }

    fn open_collection(
        &self,
        name: &CollectionName,
        exclusive: bool,
    ) -> Result<LockedCollection, EvidenceError> {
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
        // any prefix of creation or deletion here.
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

struct VerifiedMembership {
    total_bytes: u64,
    blob_sizes: BTreeMap<String, u64>,
}

impl LockedCollection {
    fn open(
        directory: Directory,
        name: &CollectionName,
        lock: Lock,
    ) -> Result<Self, EvidenceError> {
        let bytes = directory.read_required(MANIFEST, MAX_MANIFEST_BYTES)?;
        let manifest: CollectionManifest = decode_json(&bytes, MANIFEST)?;
        if manifest.collection != *name
            || manifest.schema_version != SCHEMA_VERSION
            || !(1..=MAX_TOTAL_BYTES).contains(&manifest.max_total_bytes)
            || !(1..=MAX_SNAPSHOTS).contains(&manifest.max_snapshots)
            || manifest.snapshots.len() > manifest.max_snapshots
            || manifest.snapshots.iter().any(|(id, entry)| {
                SnapshotId::parse(id).is_err()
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
            passage: read.projection[range.clone()].to_owned(),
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
        if !self
            .manifest
            .snapshots
            .values()
            .any(|entry| entry.acquired_sha256 == digest)
        {
            return Err(EvidenceError::NotFound(digest.into()));
        }
        self.read_blob(digest, self.manifest.max_total_bytes)
    }

    fn read_record_and_projection(
        &self,
        snapshot_id: &SnapshotId,
        entry: &ManifestSnapshotEntry,
    ) -> Result<(SnapshotRecord, String), EvidenceError> {
        let record_name = record_filename(snapshot_id);
        let encoded = self
            .snapshots
            .read_required(&record_name, entry.bytes_on_disk)?;
        if sha256_hex(&encoded) != entry.record_sha256 {
            return Err(integrity(&record_name));
        }
        let record: SnapshotRecord = decode_json(&encoded, &record_name)?;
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

    fn read_blob(&self, digest: &str, max_bytes: u64) -> Result<Vec<u8>, EvidenceError> {
        let filename = blob_filename(digest);
        let bytes = self.blobs.read_required(&filename, max_bytes)?;
        if sha256_hex(&bytes) != digest {
            return Err(integrity(&filename));
        }
        Ok(bytes)
    }

    fn verify_blob(&self, digest: &str, size: u64) -> Result<(), EvidenceError> {
        if self.read_blob(digest, size)?.len() as u64 != size {
            return Err(integrity(&blob_filename(digest)));
        }
        Ok(())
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
        let live_snapshots: BTreeSet<_> =
            self.manifest.snapshots.keys().map(String::as_str).collect();
        self.snapshots.remove_matching(|name| {
            name.starts_with(".tmp-")
                || [".json", ".md"].into_iter().any(|suffix| {
                    name.strip_suffix(suffix).is_some_and(|id| {
                        SnapshotId::parse(id).is_ok() && !live_snapshots.contains(id)
                    })
                })
        })?;
        self.blobs.remove_matching(|name| {
            name.starts_with(".tmp-")
                || name
                    .strip_suffix(".blob")
                    .is_some_and(|digest| valid_digest(digest) && !blobs.contains_key(digest))
        })?;
        self.directory
            .remove_matching(|name| name.starts_with(".tmp-"))
    }

    fn encode_manifest(&self) -> Result<Vec<u8>, EvidenceError> {
        let encoded = json_bytes(&self.manifest)?;
        if encoded.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(EvidenceError::BudgetExceeded("manifest byte limit".into()));
        }
        Ok(encoded)
    }

    fn write_manifest(&self) -> Result<(), EvidenceError> {
        self.directory.replace(MANIFEST, &self.encode_manifest()?)
    }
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
