use super::*;
use crate::evidence::ops::{recover_evidence, RecoveryAction};
use crate::evidence::store::transaction::{Stage, INTERRUPT_AT};

pub(super) fn purge(state: &StateDirectory, name: &CollectionName, id: &str) {
    let prior = recover_evidence(state.path(), name, RecoveryAction::Preview).unwrap();
    let result = recover_evidence(
        state.path(),
        name,
        RecoveryAction::Purge {
            preview: &prior.preview,
            id,
        },
    )
    .unwrap();
    assert_eq!(result.action, "purge");
}

fn forget(path: &Path, record: &SnapshotRecord, adjust_total: bool) {
    let file = path.join("manifest.json");
    let mut manifest: CollectionManifest =
        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let entry = manifest
        .snapshots
        .remove(record.snapshot_id.as_str())
        .unwrap();
    if adjust_total {
        manifest.total_bytes -= entry.bytes_on_disk;
        if !manifest
            .snapshots
            .values()
            .any(|other| other.acquired_sha256 == entry.acquired_sha256)
        {
            manifest.total_bytes -= record.source_bytes;
        }
    }
    fs::write(file, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

fn first_capture(
    state: &StateDirectory,
    name: &CollectionName,
) -> Result<SnapshotRecord, EvidenceError> {
    EvidenceStore::commit_with_initial_manifest(
        state.path(),
        CollectionManifest::empty(name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None).unwrap(),
        local_snapshot(b"new raw bytes", &document("# New\n\nBody")),
        None,
        McpAccess::None,
        |_| Ok(()),
        |_| Ok(()),
    )
}

#[test]
fn losing_membership_pauses_only_affected_writes_and_preserves_exact_archived_bytes() {
    for adjust_total in [false, true] {
        let state = StateDirectory::new();
        let (store, name, path) = initialize(&state, 8);
        let first = store
            .commit_snapshot(&name, local_snapshot(b"first", &document("# First")))
            .unwrap();
        let second = store
            .commit_snapshot(
                &name,
                local_snapshot(b"second", &document("# Second\n\népreuve")),
            )
            .unwrap();
        let original = store.list_snapshots(&name).unwrap();
        let first_quote = store.read_citation(&handle(&name, &first), true).unwrap();
        let second_quote = store.read_citation(&handle(&name, &second), true).unwrap();
        forget(&path, &second, adjust_total);
        let id = second.snapshot_id.as_str();
        let preserved = [
            path.join("manifest.json"),
            path.join(format!("snapshots/{id}.json")),
            path.join(format!("snapshots/{id}.md")),
            path.join(format!("blobs/{}.blob", second.acquired_sha256)),
            state.path().join("evidence/.locks/audit.sequence"),
        ]
        .map(|file| {
            let bytes = fs::read(&file).unwrap();
            (file, bytes)
        });
        for error in [
            store
                .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
                .unwrap_err(),
            store
                .commit_snapshot(&name, local_snapshot(b"third", &document("# Third")))
                .unwrap_err(),
            first_capture(&state, &name).unwrap_err(),
            store
                .delete_snapshot(&name, &first.snapshot_id)
                .unwrap_err(),
            store.delete_collection(&name).unwrap_err(),
        ] {
            assert_eq!(error.kind(), "integrity_mismatch");
            assert!(error.to_string().contains("pleb evidence recover audit"));
        }
        first_capture(&state, &CollectionName::parse("other").unwrap()).unwrap();
        assert_eq!(
            store
                .read_citation(&handle(&name, &first), true)
                .unwrap()
                .passage(),
            first_quote.passage()
        );
        assert_eq!(
            store
                .read_citation(&handle(&name, &second), true)
                .unwrap_err()
                .kind(),
            "not_found"
        );
        assert_eq!(store.list_snapshots(&name).unwrap().snapshots.len(), 1);
        let preview = recover_evidence(state.path(), &name, RecoveryAction::Preview).unwrap();
        assert_eq!(preview.candidates.len(), 1);
        let item = &preview.candidates[0];
        assert_eq!(item.id, id);
        assert_eq!(item.status, "intact");
        assert!(!item.shared_blob && !item.requires_mcp_consent);
        let to = state.path().join("exported");
        let export = |to: &Path| {
            recover_evidence(
                state.path(),
                &name,
                RecoveryAction::Export {
                    preview: &preview.preview,
                    id,
                    to,
                },
            )
        };
        assert!(export(&path.join("bad")).is_err());
        assert!(!path.join("bad").exists());
        export(&to).unwrap();
        assert_eq!(fs::metadata(&to).unwrap().mode() & 0o777, 0o700);
        for (file, bytes) in &preserved[1..4] {
            let copy = to.join(file.file_name().unwrap());
            assert_eq!(fs::metadata(&copy).unwrap().mode() & 0o777, 0o600);
            assert_eq!(&fs::read(copy).unwrap(), bytes);
        }
        assert!(export(&to).is_err());
        for (file, bytes) in &preserved {
            assert_eq!(&fs::read(file).unwrap(), bytes);
        }
        let (projection, saved) = &preserved[2];
        fs::write(projection, vec![b'x'; saved.len()]).unwrap();
        let restore = || {
            recover_evidence(
                state.path(),
                &name,
                RecoveryAction::Restore {
                    preview: &preview.preview,
                    id,
                    allow_mcp_exposure: false,
                },
            )
        };
        assert!(restore().unwrap_err().to_string().contains("stale"));
        let invalid = recover_evidence(state.path(), &name, RecoveryAction::Preview).unwrap();
        assert_eq!(invalid.candidates[0].status, "incomplete");
        assert!(recover_evidence(
            state.path(),
            &name,
            RecoveryAction::Restore {
                preview: &invalid.preview,
                id,
                allow_mcp_exposure: true,
            }
        )
        .is_err());
        fs::write(projection, saved).unwrap();
        restore().unwrap();
        assert!(restore().is_err());
        assert_eq!(store.list_snapshots(&name).unwrap(), original);
        assert_eq!(
            store
                .read_citation(&handle(&name, &second), true)
                .unwrap()
                .passage(),
            second_quote.passage()
        );
        for (file, bytes) in &preserved[1..4] {
            assert_eq!(&fs::read(file).unwrap(), bytes);
        }
        first_capture(&state, &name).unwrap();
    }
}

#[test]
fn recovery_revalidates_exposure_and_preserves_shared_blob_and_unknown_fields() {
    let state = StateDirectory::new();
    let store = EvidenceStore::new(state.path()).unwrap();
    let name = CollectionName::parse("exposed").unwrap();
    store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::ReadOnly)
        .unwrap();
    let raw = b"shared source";
    let one = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# One")))
        .unwrap();
    let two = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# Two")))
        .unwrap();
    let three = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# Three")))
        .unwrap();
    let path = state.path().join("evidence/exposed");
    let file = path.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["new_field"] = serde_json::json!({"nested": 0});
    manifest["snapshots"][one.snapshot_id.as_str()]["new_field"] = serde_json::json!([1, 2]);
    fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    forget(&path, &two, true);
    forget(&path, &three, true);
    let list = || recover_evidence(state.path(), &name, RecoveryAction::Preview).unwrap();
    let before = list();
    assert_eq!(before.candidates.len(), 2);
    assert!(before
        .candidates
        .iter()
        .all(|c| c.shared_blob && c.requires_mcp_consent));
    let read = || {
        ops::read_evidence_citation_with_access(
            state.path(),
            &handle(&name, &three),
            ops::CitationOptions {
                offset: 0,
                max_bytes: None,
                verify_blob: true,
                structure: None,
            },
            McpAccess::ReadOnly,
        )
    };
    assert!(read().is_err());
    let restore = |preview, allow_mcp_exposure| {
        recover_evidence(
            state.path(),
            &name,
            RecoveryAction::Restore {
                preview,
                id: three.snapshot_id.as_str(),
                allow_mcp_exposure,
            },
        )
    };
    assert_eq!(
        restore(&before.preview, false).unwrap_err().kind(),
        "evidence_access_denied"
    );
    assert!(read().is_err());
    purge(&state, &name, two.snapshot_id.as_str());
    assert!(restore(&before.preview, true)
        .unwrap_err()
        .to_string()
        .contains("stale"));
    let after = list();
    assert!(after.candidates[0].shared_blob);
    restore(&after.preview, true).unwrap();
    read().unwrap();
    assert!(list().candidates.is_empty());
    assert!(ops::verify_evidence(state.path(), Some(&name)).unwrap().ok);
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(manifest["new_field"]["nested"], 0);
    assert_eq!(
        manifest["snapshots"][one.snapshot_id.as_str()]["new_field"],
        serde_json::json!([1, 2])
    );
}

#[test]
fn two_unlisted_references_keep_blob_until_last_explicit_purge() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 8);
    let raw = b"shared";
    let a = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# First")))
        .unwrap();
    let b = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# Second")))
        .unwrap();
    forget(&path, &a, true);
    forget(&path, &b, true);
    let blob = path.join(format!("blobs/{}.blob", b.acquired_sha256));
    purge(&state, &name, a.snapshot_id.as_str());
    assert_eq!(fs::read(&blob).unwrap(), raw);
    purge(&state, &name, b.snapshot_id.as_str());
    assert!(!blob.exists());
    assert_eq!(store.list_snapshots(&name).unwrap().total_bytes, 0);
    assert!(ops::verify_evidence(state.path(), Some(&name)).unwrap().ok);
}

fn reopen_twice(state: &StateDirectory, name: &CollectionName) -> CollectionManifest {
    let init = || {
        EvidenceStore::open_existing(state.path())
            .unwrap()
            .unwrap()
            .init_collection(name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
            .unwrap()
    };
    let first = init();
    assert_eq!(first, init());
    let verified = ops::verify_evidence(state.path(), Some(name)).unwrap();
    assert!(verified.ok && verified.collections[0].orphan_files.is_empty());
    assert!(!state
        .path()
        .join(format!("evidence/{name}/.transaction.json"))
        .exists());
    first
}

#[test]
fn interrupted_publications_converge_to_exact_manifest_on_both_sides_of_commit() {
    for stage in [
        Stage::Intent,
        Stage::Sequence,
        Stage::Blob,
        Stage::Projection,
        Stage::Record,
        Stage::Manifest,
        Stage::Published,
        Stage::Finalizing,
    ] {
        let state = StateDirectory::new();
        let (store, name, _) = initialize(&state, 8);
        let one = store
            .commit_snapshot(&name, local_snapshot(b"one", &document("# One")))
            .unwrap();
        let quote = store.read_citation(&handle(&name, &one), true).unwrap();
        INTERRUPT_AT.set(Some(stage));
        assert!(
            store
                .commit_snapshot(&name, local_snapshot(b"two", &document("# Two")))
                .is_err(),
            "{stage:?}"
        );
        let expected = store.list_snapshots(&name).unwrap();
        assert_eq!(
            expected.snapshots.len(),
            if matches!(
                stage,
                Stage::Manifest | Stage::Published | Stage::Finalizing
            ) {
                2
            } else {
                1
            }
        );
        assert_eq!(reopen_twice(&state, &name), expected);
        assert_eq!(
            store
                .read_citation(&handle(&name, &one), true)
                .unwrap()
                .passage(),
            quote.passage()
        );

        let fresh = CollectionName::parse("fresh").unwrap();
        INTERRUPT_AT.set(Some(stage));
        assert!(first_capture(&state, &fresh).is_err(), "{stage:?}");
        let committed = matches!(stage, Stage::Published | Stage::Finalizing);
        assert_eq!(store.list_snapshots(&fresh).is_ok(), committed);
        assert_eq!(
            reopen_twice(&state, &fresh).snapshots.len(),
            usize::from(committed)
        );
        first_capture(&state, &fresh).unwrap();
    }
}

#[test]
fn interrupted_deletes_converge_without_losing_shared_or_remaining_bytes() {
    for stage in [
        Stage::Intent,
        Stage::Manifest,
        Stage::Unlinked,
        Stage::Finalizing,
    ] {
        let state = StateDirectory::new();
        let (store, name, _) = initialize(&state, 8);
        let a = store
            .commit_snapshot(&name, local_snapshot(b"same", &document("# One")))
            .unwrap();
        let b = store
            .commit_snapshot(&name, local_snapshot(b"same", &document("# Two")))
            .unwrap();
        INTERRUPT_AT.set(Some(stage));
        assert!(
            store.delete_snapshot(&name, &a.snapshot_id).is_err(),
            "{stage:?}"
        );
        let after = reopen_twice(&state, &name);
        assert_eq!(
            after.snapshots.contains_key(a.snapshot_id.as_str()),
            stage == Stage::Intent
        );
        store.read_citation(&handle(&name, &b), true).unwrap();

        INTERRUPT_AT.set(Some(Stage::Intent));
        assert!(store.delete_collection(&name).is_err());
        assert_eq!(reopen_twice(&state, &name), after);
        INTERRUPT_AT.set(Some(Stage::Published));
        assert!(store.delete_collection(&name).is_err());
        assert!(store.list_snapshots(&name).is_err());
        assert!(reopen_twice(&state, &name).snapshots.is_empty());
    }
}

#[test]
fn altered_transaction_files_are_never_silently_reclaimed() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 8);
    INTERRUPT_AT.set(Some(Stage::Record));
    assert!(store
        .commit_snapshot(&name, local_snapshot(b"source", &document("# Body")))
        .is_err());
    let files: Vec<_> = fs::read_dir(path.join("snapshots"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 2);
    let blob = path.join(format!(
        "blobs/{}.blob",
        crate::fetch::sha256_hex(b"source")
    ));
    fs::write(&blob, b"edited").unwrap();
    for _ in 0..2 {
        assert!(store
            .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
            .is_err());
        assert!(files.iter().all(|file| file.exists()));
        assert_eq!(fs::read(&blob).unwrap(), b"edited");
        assert!(path.join(".transaction.json").exists());
    }
}

#[test]
fn staged_cleanup_requires_claims_and_survives_torn_retirement() {
    for stage in [Stage::RetiredFiles, Stage::RetiredManifest] {
        let state = StateDirectory::new();
        let name = CollectionName::parse("staged").unwrap();
        first_capture(&state, &name).unwrap();
        let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
        INTERRUPT_AT.set(Some(stage));
        assert!(store.delete_collection(&name).is_err());
        assert!(store.list_snapshots(&name).is_err());
        assert!(reopen_twice(&state, &name).snapshots.is_empty());
    }
    let state = StateDirectory::new();
    let name = CollectionName::parse("fresh").unwrap();
    INTERRUPT_AT.set(Some(Stage::Record));
    assert!(first_capture(&state, &name).is_err());
    let staged = state.path().join("evidence/.tmp-init-fresh");
    let unrelated = staged.join(format!("snapshots/{SNAPSHOT}.md"));
    orphan(&unrelated);
    assert!(first_capture(&state, &name).is_err());
    assert_eq!(fs::read(&unrelated).unwrap(), b"crashed write");
    assert_eq!(fs::read_dir(staged.join("snapshots")).unwrap().count(), 3);
}

#[test]
fn replay_protects_unlisted_source_references_added_after_a_crash() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 8);
    let raw = b"shared between archives";
    let old = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# Old")))
        .unwrap();
    let copies = ["md", "json"].map(|ext| {
        let file = path.join(format!("snapshots/{}.{ext}", old.snapshot_id));
        let bytes = fs::read(&file).unwrap();
        (file, bytes)
    });
    store.delete_snapshot(&name, &old.snapshot_id).unwrap();
    INTERRUPT_AT.set(Some(Stage::Record));
    assert!(store
        .commit_snapshot(&name, local_snapshot(raw, &document("# New")))
        .is_err());
    for (file, bytes) in copies {
        orphan(&file);
        fs::write(file, bytes).unwrap();
    }
    assert!(store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
        .is_err());
    let remaining = recover_evidence(state.path(), &name, RecoveryAction::Preview).unwrap();
    assert_eq!(remaining.candidates.len(), 1);
    assert_eq!(remaining.candidates[0].id, old.snapshot_id.as_str());
    assert_eq!(remaining.candidates[0].status, "intact");
}

#[test]
fn recovery_itself_is_repeatable_after_interruption() {
    for stage in [
        Stage::Intent,
        Stage::Manifest,
        Stage::Unlinked,
        Stage::Finalizing,
    ] {
        for restore in [false, true] {
            if restore && stage == Stage::Unlinked {
                continue;
            }
            let state = StateDirectory::new();
            let (store, name, path) = initialize(&state, 8);
            let record = first_capture(&state, &name).unwrap();
            forget(&path, &record, true);
            let prior = recover_evidence(state.path(), &name, RecoveryAction::Preview).unwrap();
            let id = record.snapshot_id.as_str();
            let apply = || {
                recover_evidence(
                    state.path(),
                    &name,
                    if restore {
                        RecoveryAction::Restore {
                            id,
                            preview: &prior.preview,
                            allow_mcp_exposure: false,
                        }
                    } else {
                        RecoveryAction::Purge {
                            id,
                            preview: &prior.preview,
                        }
                    },
                )
            };
            INTERRUPT_AT.set(Some(stage));
            assert!(apply().is_err());
            assert!(recover_evidence(state.path(), &name, RecoveryAction::Preview).is_err());
            if store
                .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
                .is_err()
            {
                assert_eq!(stage, Stage::Intent);
                apply().unwrap();
            }
            let after = reopen_twice(&state, &name);
            assert_eq!(after.snapshots.contains_key(id), restore);
            assert_eq!(
                store.read_citation(&handle(&name, &record), true).is_ok(),
                restore
            );
        }
    }
}
