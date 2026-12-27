//! The manifest is the only publication point. An intent authorizes cleanup
//! of exact files on one side of a single manifest transition. It never
//! authorizes inferring membership from a directory listing.

use super::*;

pub(super) const INTENT: &str = ".transaction.json";
const MAX_INTENT_BYTES: u64 = 8 * 1024;

pub(super) type Dirs<'a> = (&'a Directory, &'a Directory, &'a Directory);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Publish,
    Remove,
    Restore,
    Retire,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct FileClaim {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

impl FileClaim {
    pub(super) fn new(name: String, bytes: u64, sha256: String) -> Self {
        Self {
            name,
            bytes,
            sha256,
        }
    }

    /// Only typed archive filenames can enter anchored filesystem calls,
    /// even if the intent was damaged on disk.
    pub(super) fn directory<'a>(&self, dirs: Dirs<'a>) -> Result<&'a Directory, EvidenceError> {
        self.validate()?;
        Ok(if self.name.ends_with(".blob") {
            dirs.1
        } else {
            dirs.2
        })
    }

    fn validate(&self) -> Result<(), EvidenceError> {
        let typed_name = self.name.strip_suffix(".blob").is_some_and(valid_digest)
            || snapshot_stem(&self.name).is_some();
        if valid_digest(&self.sha256) && self.bytes <= MAX_TOTAL_BYTES && typed_name {
            Ok(())
        } else {
            Err(integrity(INTENT))
        }
    }

    fn check_unpublished(
        &self,
        dirs: Dirs<'_>,
        manifest: &CollectionManifest,
    ) -> Result<(), EvidenceError> {
        let dir = self.directory(dirs)?;
        let referenced = match snapshot_stem(&self.name) {
            Some(id) => manifest.snapshots.contains_key(id),
            None => manifest.snapshots.values().any(|entry| {
                self.name.strip_suffix(".blob") == Some(entry.acquired_sha256.as_str())
            }),
        };
        if referenced {
            return Err(integrity("transaction would remove a committed member"));
        }
        if dir.exists(&self.name)? {
            dir.verify_sha256_exact(&self.name, self.bytes, &self.sha256)?;
        }
        Ok(())
    }
}

pub(super) fn snapshot_stem(name: &str) -> Option<&str> {
    name.strip_suffix(".md")
        .or_else(|| name.strip_suffix(".json"))
        .filter(|id| SnapshotId::is_valid(id))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Transaction {
    version: u32,
    collection: CollectionName,
    operation: Operation,
    before: Option<String>,
    after: String,
    files: Vec<FileClaim>,
}

impl Transaction {
    pub(super) fn begin(
        directory: &Directory,
        collection: &CollectionName,
        operation: Operation,
        encoded_after: &[u8],
        files: Vec<FileClaim>,
    ) -> Result<Self, EvidenceError> {
        if directory.exists(INTENT)? {
            return Err(integrity("pending evidence transaction"));
        }
        let before = directory
            .read_optional(MANIFEST, MAX_MANIFEST_BYTES)?
            .map(|bytes| sha256_hex(&bytes));
        let txn = Self {
            version: 1,
            collection: collection.clone(),
            operation,
            before,
            after: sha256_hex(encoded_after),
            files,
        };
        let encoded = json_bytes(&txn)?;
        if encoded.len() as u64 > MAX_INTENT_BYTES {
            return Err(integrity(INTENT));
        }
        directory.replace(INTENT, &encoded)?;
        checkpoint(Stage::Intent)?;
        Ok(txn)
    }

    fn read(directory: &Directory, name: &CollectionName) -> Result<Option<Self>, EvidenceError> {
        let Some(bytes) = directory.read_optional(INTENT, MAX_INTENT_BYTES)? else {
            return Ok(None);
        };
        let txn: Self = decode_json(&bytes, INTENT)?;
        if txn.version != 1
            || txn.collection != *name
            || txn.files.len() > 3
            || !valid_digest(&txn.after)
            || txn
                .before
                .as_deref()
                .is_some_and(|hash| !valid_digest(hash))
            || (txn.operation != Operation::Publish && txn.before.is_none())
            || (matches!(txn.operation, Operation::Restore | Operation::Retire)
                && !txn.files.is_empty())
            || (txn.operation == Operation::Retire && txn.before.as_ref() != Some(&txn.after))
        {
            return Err(integrity(INTENT));
        }
        for file in &txn.files {
            file.validate()?;
        }
        Ok(Some(txn))
    }

    /// Initial creation and retirement never expose a partially populated
    /// directory under a live name. Validate the remaining files before
    /// clearing a staging directory, including after interrupted cleanup.
    pub(super) fn validate_staging(
        directory: &Directory,
        name: &CollectionName,
        initializing: bool,
    ) -> Result<(), EvidenceError> {
        let txn = Self::read(directory, name)?;
        if txn.as_ref().is_some_and(|txn| {
            if initializing {
                txn.operation != Operation::Publish || txn.before.is_some()
            } else {
                txn.operation != Operation::Retire
            }
        }) {
            return Err(integrity(INTENT));
        }
        let raw = directory.read_optional(MANIFEST, MAX_MANIFEST_BYTES)?;
        let manifest: Option<CollectionManifest> = if let Some(bytes) = raw {
            if txn
                .as_ref()
                .is_some_and(|txn| sha256_hex(&bytes) != txn.after)
                || (initializing && txn.is_none())
            {
                return Err(integrity(MANIFEST));
            }
            let value =
                decode_versioned(&bytes, MANIFEST, |m: &CollectionManifest| m.schema_version)?;
            if value.collection != *name {
                return Err(integrity(MANIFEST));
            }
            Some(value)
        } else {
            None
        };
        for child in ["snapshots", "blobs"] {
            let Some(entries) = directory.open_optional(child)? else {
                continue;
            };
            entries.remove_matching(is_orphan_temp)?;
            if initializing {
                entries.try_for_each_name(|file| {
                    let claim = txn
                        .as_ref()
                        .and_then(|txn| txn.files.iter().find(|claim| claim.name == file))
                        .filter(|claim| claim.name.ends_with(".blob") == (child == "blobs"))
                        .ok_or_else(|| {
                            integrity("unclaimed file in interrupted collection creation")
                        })?;
                    entries.verify_sha256_exact(file, claim.bytes, &claim.sha256)
                })?;
            } else {
                // Legacy retirement had no intent. Even there, require
                // proof of membership before resuming destruction.
                require_members(&entries, child, manifest.as_ref())?;
            }
        }
        require_known_root(directory)
    }

    /// Only the old or new exact manifest bytes are a recognized state. An
    /// uncertain rename is resolved by observing which one is actually live.
    pub(super) fn replay(
        dirs: Dirs<'_>,
        manifest: &CollectionManifest,
    ) -> Result<(), EvidenceError> {
        let Some(mut txn) = Self::read(dirs.0, &manifest.collection)? else {
            return Ok(());
        };
        let observed = sha256_hex(&dirs.0.read_required(MANIFEST, MAX_MANIFEST_BYTES)?);
        let published = observed == txn.after;
        if !published && txn.before.as_deref() != Some(&observed) {
            return Err(integrity(
                "manifest does not match the pending evidence transaction",
            ));
        }
        // The manifest and any interrupted link/unlink pairs must be
        // durable before we remove a file the manifest no longer references.
        dirs.0.sync()?;
        remove_temps(dirs)?;
        if matches!(
            (txn.operation, published),
            (Operation::Publish, false) | (Operation::Remove, true)
        ) {
            // Files added independently after interruption have no claim
            // in this transaction. Never take away their only source.
            if txn.files.iter().any(|file| file.name.ends_with(".blob")) {
                let mut preserve = false;
                dirs.2.try_for_each_name(|file| {
                    if file.ends_with(".json")
                        && is_orphan_snapshot(file, manifest)
                        && !txn.files.iter().any(|claim| claim.name == file)
                    {
                        let bytes = dirs.2.read_required(file, MAX_RECORD_JSON_BYTES as u64)?;
                        preserve |= match serde_json::from_slice::<SourceDigest>(&bytes) {
                            Ok(source) => txn.files.iter().any(|claim| {
                                claim.name.strip_suffix(".blob")
                                    == Some(source.acquired_sha256.as_str())
                            }),
                            Err(_) => true,
                        };
                    }
                    Ok(())
                })?;
                if preserve {
                    txn.files.retain(|file| !file.name.ends_with(".blob"));
                }
            }
            txn.remove_files(dirs, manifest)?;
        }
        Self::finish(dirs.0)
    }

    pub(super) fn remove_files(
        &self,
        dirs: Dirs<'_>,
        manifest: &CollectionManifest,
    ) -> Result<(), EvidenceError> {
        // Validate the entire remaining set before removing the first byte.
        for file in &self.files {
            file.check_unpublished(dirs, manifest)?;
        }
        for file in &self.files {
            file.directory(dirs)?.unlink_if_present(&file.name)?;
            checkpoint(Stage::Unlinked)?;
        }
        dirs.2.sync()?;
        dirs.1.sync()?;
        Ok(())
    }

    pub(super) fn finish(directory: &Directory) -> Result<(), EvidenceError> {
        checkpoint(Stage::Finalizing)?;
        directory.unlink(INTENT)?;
        directory.sync()
    }
}

pub(super) fn require_known_root(directory: &Directory) -> Result<(), EvidenceError> {
    directory.try_for_each_name(|name| {
        if matches!(name, MANIFEST | INTENT | "snapshots" | "blobs") || is_orphan_temp(name) {
            Ok(())
        } else {
            Err(integrity("unknown file in evidence collection"))
        }
    })
}

pub(super) fn require_members(
    directory: &Directory,
    child: &str,
    manifest: Option<&CollectionManifest>,
) -> Result<(), EvidenceError> {
    let live: HashSet<_> = manifest
        .into_iter()
        .flat_map(|manifest| manifest.snapshots.values())
        .map(|entry| entry.acquired_sha256.as_str())
        .collect();
    directory.try_for_each_name(|file| {
        let known = if child == "snapshots" {
            snapshot_stem(file)
                .is_some_and(|id| manifest.is_some_and(|m| m.snapshots.contains_key(id)))
        } else {
            file.strip_suffix(".blob")
                .is_some_and(|digest| valid_digest(digest) && live.contains(digest))
        };
        if known || is_orphan_temp(file) {
            Ok(())
        } else {
            Err(integrity("unknown file in evidence collection"))
        }
    })
}

pub(super) fn remove_temps((directory, blobs, snapshots): Dirs<'_>) -> Result<(), EvidenceError> {
    for dir in [directory, snapshots, blobs] {
        dir.remove_matching(is_orphan_temp)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::evidence) enum Stage {
    Intent,
    Sequence,
    Blob,
    Projection,
    Record,
    Manifest,
    Published,
    Unlinked,
    Finalizing,
    RetiredFiles,
    RetiredManifest,
}

#[cfg(test)]
thread_local! {
    pub(in crate::evidence) static INTERRUPT_AT: std::cell::Cell<Option<Stage>> = const { std::cell::Cell::new(None) };
}

#[inline]
pub(super) fn checkpoint(_stage: Stage) -> Result<(), EvidenceError> {
    #[cfg(test)]
    if INTERRUPT_AT.get() == Some(_stage) {
        INTERRUPT_AT.set(None);
        return Err(io::Error::other("interrupted evidence transaction").into());
    }
    Ok(())
}
