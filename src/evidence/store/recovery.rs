//! Local decisions for files outside the publication manifest. Never offered
//! via MCP. A preview binds both membership and every unlisted byte so an
//! intervening change (including a newly shared blob) requires a new decision.

use super::*;

pub enum RecoveryAction<'a> {
    Preview,
    Restore {
        preview: &'a str,
        id: &'a str,
        allow_mcp_exposure: bool,
    },
    Purge {
        preview: &'a str,
        id: &'a str,
    },
    Export {
        preview: &'a str,
        id: &'a str,
        to: &'a Path,
    },
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RecoveryOutput {
    pub collection: CollectionName,
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub preview: String,
    pub candidates: Vec<RecoveryCandidate>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RecoveryCandidate {
    pub id: String,
    /// All bytes in an export, including any shared source blob.
    pub bytes: u64,
    pub status: &'static str,
    pub shared_blob: bool,
    pub requires_mcp_consent: bool,
}

impl std::fmt::Display for RecoveryOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = &self.id {
            return write!(f, "{} {} {} complete", self.collection, self.action, id);
        }
        writeln!(f, "{} preview {}", self.collection, self.preview)?;
        if self.candidates.is_empty() {
            return write!(f, "No unlisted files.");
        }
        for candidate in &self.candidates {
            write!(
                f,
                "{}  {}  {} bytes",
                candidate.id, candidate.status, candidate.bytes
            )?;
            if candidate.shared_blob {
                write!(f, "  shared source retained on purge")?;
            }
            if candidate.requires_mcp_consent {
                write!(f, "  restore requires --allow-mcp-exposure")?;
            }
            writeln!(f)?;
        }
        write!(f, "Choose --export ID --to NEW_DIRECTORY, --purge ID or --restore ID (intact only) with --preview {}", self.preview)
    }
}

struct Candidate {
    info: RecoveryCandidate,
    files: Vec<FileClaim>,
    entry: Option<ManifestSnapshotEntry>,
}

impl Candidate {
    fn new(id: String, files: Vec<FileClaim>) -> Self {
        Self {
            info: RecoveryCandidate {
                id,
                bytes: files.iter().map(|file| file.bytes).sum(),
                status: "incomplete",
                shared_blob: false,
                requires_mcp_consent: false,
            },
            files,
            entry: None,
        }
    }
}

impl LockedCollection {
    /// Inventory unresolved finals only. Ignore private scratch names that
    /// the next ordinary writer can safely remove. Hash blobs by streaming.
    fn recovery_files(&self) -> Result<Vec<FileClaim>, EvidenceError> {
        let mut files = Vec::new();
        self.visit_orphans(|_, dir, name| {
            if is_orphan_temp(name) {
                return Ok(());
            }
            if files.len() >= MAX_SNAPSHOTS * 3 {
                return Err(EvidenceError::BudgetExceeded("recovery file limit".into()));
            }
            let (bytes, hash) = dir.hash_file(name, MAX_TOTAL_BYTES)?;
            files.push(FileClaim::new(name.to_owned(), bytes, hash));
            Ok(())
        })?;
        files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(files)
    }

    fn restore_entry(
        &self,
        id: &SnapshotId,
        bytes: &[u8],
        blob: &FileClaim,
    ) -> Result<ManifestSnapshotEntry, EvidenceError> {
        let name = record_filename(id);
        let record: SnapshotRecord =
            decode_versioned(bytes, &name, |r: &SnapshotRecord| r.schema_version)?;
        if record.content_outcome != ContentOutcome::Complete
            || !valid_digest(&record.projected_sha256)
            || !valid_digest(&record.acquired_sha256)
            || record.source_bytes != blob.bytes
            || record.acquired_sha256 != blob.sha256
            || record.projected_bytes == 0
        {
            return Err(integrity(&name));
        }
        // Newer v1 records bind provenance and digests into the ID. Older
        // records have no capture sequence and retain their original ID.
        if let Some(seq) = record.capture_seq {
            let mut identity = snapshot_provenance(&record)?;
            identity.extend_from_slice(&seq.to_be_bytes());
            if seq == 0 || SnapshotId::derive(&identity) != *id {
                return Err(integrity(&name));
            }
        }
        let entry = ManifestSnapshotEntry::from_record(&record, bytes)?;
        self.read_record_and_projection(id, &entry)?;
        Ok(entry)
    }

    fn candidates(
        &self,
        files: Vec<FileClaim>,
        verified: &VerifiedMembership,
    ) -> Result<Vec<Candidate>, EvidenceError> {
        let mut groups = BTreeMap::<String, Vec<FileClaim>>::new();
        let mut blobs = BTreeMap::new();
        for file in files {
            if let Some(id) = snapshot_stem(&file.name) {
                groups.entry(id.to_owned()).or_default().push(file);
            } else if let Some(digest) = file.name.strip_suffix(".blob") {
                blobs.insert(digest.to_owned(), file);
            }
        }
        let mut references = BTreeMap::<String, usize>::new();
        let mut candidates = Vec::new();
        for (id, files) in groups {
            let id = SnapshotId::parse(&id)?;
            let mut candidate = Candidate::new(id.to_string(), files);
            let record_file = candidate
                .files
                .iter()
                .find(|file| file.name.ends_with(".json"));
            if let Some(file) =
                record_file.filter(|file| file.bytes <= MAX_RECORD_JSON_BYTES as u64)
            {
                let bytes = self.snapshots.read_exact(&file.name, file.bytes)?;
                if sha256_hex(&bytes) != file.sha256 {
                    return Err(integrity(&file.name));
                }
                if peek_schema_version(&bytes, &file.name).is_err() {
                    candidate.info.status = "unsupported_schema_version";
                }
                if let Ok(source) = serde_json::from_slice::<SourceDigest>(&bytes) {
                    let digest = source.acquired_sha256;
                    let blob = verified
                        .blob_sizes
                        .get(&digest)
                        .map(|size| FileClaim::new(blob_filename(&digest), *size, digest.clone()))
                        .or_else(|| blobs.get(&digest).cloned());
                    if let Some(blob) = blob {
                        *references.entry(digest).or_default() += 1;
                        match self.restore_entry(&id, &bytes, &blob) {
                            Ok(entry) => {
                                candidate.info.status = "intact";
                                candidate.info.requires_mcp_consent =
                                    self.manifest.mcp_access != McpAccess::None;
                                candidate.entry = Some(entry);
                            }
                            Err(EvidenceError::Storage(error)) => return Err(error.into()),
                            Err(_) => {}
                        }
                        candidate.info.bytes += blob.bytes;
                        candidate.files.push(blob);
                    }
                }
            }
            candidates.push(candidate);
        }
        // Never remove a blob used by a committed or another unlisted
        // record. A malformed record's inferred association alone also
        // cannot authorize deleting the blob.
        for candidate in &mut candidates {
            if let Some(digest) = candidate
                .files
                .last()
                .and_then(|f| f.name.strip_suffix(".blob"))
            {
                candidate.info.shared_blob =
                    verified.blob_sizes.contains_key(digest) || references[digest] > 1;
            }
        }
        for (digest, blob) in blobs {
            if !references.contains_key(&digest) {
                let mut candidate = Candidate::new(digest, vec![blob]);
                candidate.info.status = "unreferenced_blob";
                candidates.push(candidate);
            }
        }
        Ok(candidates)
    }
}

/// Local recovery never promotes or deletes an unlisted file implicitly.
/// Preview and apply take the same exclusive lock and repeat all validation.
pub fn recover_evidence(
    state_dir: &Path,
    collection: &CollectionName,
    action: RecoveryAction<'_>,
) -> Result<RecoveryOutput, EvidenceError> {
    let store = EvidenceStore::open_existing(state_dir)?
        .ok_or_else(|| EvidenceError::NotFound(collection.to_string()))?;
    let mut locked = store.open_collection(collection, true)?;
    let verified = locked.verify_membership()?;
    if locked.directory.exists(INTENT)? {
        return Err(integrity(
            "interrupted transaction. Rerun evidence init with the same settings before recovery",
        ));
    }
    let files = locked.recovery_files()?;
    let manifest = locked
        .directory
        .read_required(MANIFEST, MAX_MANIFEST_BYTES)?;
    let preview = sha256_hex(&json_bytes(&(
        "recovery-v1",
        sha256_hex(&manifest),
        &files,
    ))?);
    let candidates = locked.candidates(files, &verified)?;
    let (operation, expected, id) = match action {
        RecoveryAction::Preview => {
            return Ok(RecoveryOutput {
                collection: collection.clone(),
                action: "preview",
                preview,
                id: None,
                candidates: candidates
                    .into_iter()
                    .map(|candidate| candidate.info)
                    .collect(),
            })
        }
        RecoveryAction::Purge { preview, id } => ("purge", preview, id),
        RecoveryAction::Restore { preview, id, .. } => ("restore", preview, id),
        RecoveryAction::Export { preview, id, .. } => ("export", preview, id),
    };
    if expected != preview {
        return Err(integrity(
            "recovery preview is stale. Preview the collection again",
        ));
    }
    let candidate = candidates
        .into_iter()
        .find(|c| c.info.id == id)
        .ok_or_else(|| {
            EvidenceError::InvalidInput("choose an ID from the recovery preview".into())
        })?;
    match action {
        RecoveryAction::Preview => unreachable!(),
        RecoveryAction::Export { to, .. } => {
            let destination = Directory::create_export(state_dir, to)?;
            for file in &candidate.files {
                file.directory(locked.dirs())?.copy_verified(
                    &file.name,
                    file.bytes,
                    &file.sha256,
                    &destination,
                )?;
            }
            destination.sync()?;
        }
        RecoveryAction::Purge { .. } => {
            let retain_blob = candidate.info.shared_blob
                || (SnapshotId::is_valid(id) && candidate.entry.is_none());
            let remove = candidate
                .files
                .into_iter()
                .filter(|file| !retain_blob || !file.name.ends_with(".blob"))
                .collect();
            locked.manifest.total_bytes = verified.total_bytes;
            locked.publish_change(Operation::Remove, remove)?;
        }
        RecoveryAction::Restore {
            allow_mcp_exposure, ..
        } => {
            let entry = candidate
                .entry
                .ok_or_else(|| integrity("only intact snapshots can be restored"))?;
            if candidate.info.requires_mcp_consent && !allow_mcp_exposure {
                return Err(EvidenceError::AccessDenied(
                    "restore into an exposed collection requires --allow-mcp-exposure".into(),
                ));
            }
            if locked.manifest.snapshots.len() >= locked.manifest.max_snapshots {
                return Err(EvidenceError::BudgetExceeded(
                    "collection snapshot limit".into(),
                ));
            }
            let blob = candidate.files.last().expect("validated source blob");
            let blob_bytes = if verified.blob_sizes.contains_key(&entry.acquired_sha256) {
                0
            } else {
                blob.bytes
            };
            locked.manifest.total_bytes = verified
                .total_bytes
                .checked_add(entry.bytes_on_disk)
                .and_then(|sum| sum.checked_add(blob_bytes))
                .filter(|sum| *sum <= locked.manifest.max_total_bytes)
                .ok_or_else(|| EvidenceError::BudgetExceeded("collection byte limit".into()))?;
            locked.manifest.snapshots.insert(id.to_owned(), entry);
            locked.publish_change(Operation::Restore, Vec::new())?;
        }
    }
    Ok(RecoveryOutput {
        collection: collection.clone(),
        action: operation,
        preview,
        id: Some(id.to_owned()),
        candidates: vec![candidate.info],
    })
}
