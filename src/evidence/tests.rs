use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::*;
mod recovery;
mod version;
use crate::extract::ExtractedDocument;
use crate::fetch::{
    ContentOutcome, ProjectedRepresentation, ProjectionRecipe, ProjectionUnitsHint,
};
use recovery::purge;

pub(crate) use crate::test_state::TempStateDir as StateDirectory;

const SNAPSHOT: &str = "ev_0123456789abcdef";

fn citation(fragment: &str) -> CitationHandle {
    CitationHandle::parse(&format!("cite:audit/{SNAPSHOT}{fragment}")).unwrap()
}

#[test]
fn identifiers_and_citation_grammar() {
    for name in ["a", "0", "our_collection-9", &"a".repeat(64)] {
        assert_eq!(CollectionName::parse(name).unwrap().as_str(), name);
    }
    for invalid in [
        "",
        "_hidden",
        "-hidden",
        ".",
        "A",
        "a/b",
        "a\n",
        "é",
        &"a".repeat(65),
    ] {
        assert!(CollectionName::parse(invalid).is_err(), "{invalid:?}");
        assert!(serde_json::from_value::<CollectionName>(serde_json::json!(invalid)).is_err());
    }
    assert_eq!(
        serde_json::to_string(&SnapshotId::parse(SNAPSHOT).unwrap()).unwrap(),
        format!("\"{SNAPSHOT}\"")
    );
    for invalid in [
        "ev_a",
        "ev_0123456789ABCDEf",
        "EV_0123456789abcdef",
        "ev_0123456789abcdef0",
    ] {
        assert!(SnapshotId::parse(invalid).is_err(), "{invalid}");
    }
    assert_eq!(citation(""), citation("#doc"));
    for fragment in [
        "#doc",
        "#toc",
        "#tail",
        "#sec:0",
        "#page:1",
        "#doc@0..2",
        "#page:12@1..10",
    ] {
        assert_eq!(
            citation(fragment).to_string(),
            format!("cite:audit/{SNAPSHOT}{fragment}")
        );
    }
    assert_eq!(
        citation("#sec:000@00..002").to_string(),
        format!("cite:audit/{SNAPSHOT}#sec:0@0..2")
    );
    for fragment in [
        "@",
        "#",
        "#page:0",
        "#sec:１",
        "#sec:+1",
        "#sec:-1",
        "#sec: 1",
        "#page:18446744073709551616",
        "#doc@2..1",
        "#doc@2..2",
        "#doc@+0..2",
        "#doc@0..2 ",
        "#doc@0..2@0..1",
        "#doc@0..2..3",
        "#doc#",
        "#doc@٠..2",
    ] {
        let error = CitationHandle::parse(&format!("cite:audit/{SNAPSHOT}{fragment}")).unwrap_err();
        assert_eq!(error.kind(), "invalid_citation", "{fragment}");
    }
}

#[test]
fn markdown_partitions_exact_bytes_and_aligns_shifted_headings() {
    let markdown = "préface\n\n# Retries\n\n```md\n# Ignore\n```\n\n## Exponential Backoff\nα\n## exponential  backoff\nβ\n";
    let units = index_projection(markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(units.len(), 4);
    assert_eq!(units[0].kind, UnitKind::Preamble);
    assert_eq!(units[0].locator, "sec:0");
    assert_eq!(units[2].heading_path, ["Retries", "Exponential Backoff"]);
    assert_eq!(units[2].alignment_key, "h:retries/exponential backoff#0");
    assert_eq!(units[3].alignment_key, "h:retries/exponential backoff#1");
    assert_eq!(units[3].occurrence, 1);
    assert_eq!(
        unit_index_sha256(&units),
        unit_index_sha256(&index_projection(markdown, &ProjectionUnitsHint::Markdown).unwrap())
    );
    let shifted = format!("# Introduction\n\n{markdown}");
    let shifted_units = index_projection(&shifted, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(shifted_units[2].alignment_key, units[2].alignment_key);
    assert_ne!(shifted_units[2].byte_start, units[2].byte_start);
    assert_eq!(
        units
            .iter()
            .map(|unit| &markdown[unit.byte_start..unit.byte_end])
            .collect::<String>(),
        markdown
    );
}

#[test]
fn markdown_scans_normalized_setext_and_keeps_indented_code_inside_its_unit() {
    let markdown = "Lead\n\nTitle\n=====\n\n    ```\n\n## Part #\nBody";
    let units = index_projection(markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(
        units
            .iter()
            .map(|unit| unit.heading.as_str())
            .collect::<Vec<_>>(),
        ["", "Title", "Part"]
    );
    assert_eq!(units[2].heading_path, ["Title", "Part"]);
    assert_eq!(
        &markdown[units[1].byte_start..units[1].byte_end],
        "Title\n=====\n\n    ```\n\n"
    );
}

#[test]
fn citations_validate_relative_utf8_ranges() {
    let markdown = "é\n# α\nβ";
    let units = index_projection(markdown, &ProjectionUnitsHint::Markdown).unwrap();
    let (range, unit) = citation("#sec:0@0..2")
        .resolve_range(markdown, &units)
        .unwrap();
    assert_eq!(&markdown[range], "é");
    assert_eq!(unit.unwrap().kind, UnitKind::Preamble);
    let (range, _) = citation("#sec:1@2..4")
        .resolve_range(markdown, &units)
        .unwrap();
    assert_eq!(&markdown[range], "α");
    assert_eq!(
        citation("").resolve_range(markdown, &units).unwrap().0,
        0..markdown.len()
    );
    for fragment in ["#doc@1..2", "#doc@0..1", "#sec:1@2..3", "#sec:0@0..4"] {
        assert_eq!(
            citation(fragment)
                .resolve_range(markdown, &units)
                .unwrap_err()
                .kind(),
            "invalid_citation"
        );
    }
    assert_eq!(
        citation("#toc")
            .resolve_range(markdown, &units)
            .unwrap_err()
            .kind(),
        "not_found"
    );
}

#[test]
fn unit_overflow_reserves_the_final_unit_for_the_tail() {
    let markdown = "### heading\nbody\n".repeat(MAX_UNITS_PER_SNAPSHOT + 2);
    let units = index_projection(&markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(units.len(), MAX_UNITS_PER_SNAPSHOT);
    let (range, unit) = citation("#tail").resolve_range(&markdown, &units).unwrap();
    assert_eq!(unit.unwrap().kind, UnitKind::OverflowTail);
    assert_eq!(&markdown[range], "### heading\nbody\n".repeat(3));
    let markdown = "## heading\n".repeat(MAX_UNITS_PER_SNAPSHOT);
    let units = index_projection(&markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(units.last().unwrap().kind, UnitKind::MarkdownSection);
}

#[test]
fn pdf_contents_and_physical_pages_use_emission_boundaries() {
    let markdown =
        "## Contents\n\n- One\n\n## Page 1\n\né\n```md\n## Page 2\n```\n\n## Page 3\n\nγ";
    let hint = ProjectionUnitsHint::Pdf {
        pages: vec![
            (1, markdown.find("## Page 1").unwrap()),
            (3, markdown.find("## Page 3").unwrap()),
        ],
        document_tail_start: None,
    };
    let units = index_projection(markdown, &hint).unwrap();
    let (range, unit) = citation("#toc").resolve_range(markdown, &units).unwrap();
    assert_eq!(&markdown[range], "## Contents\n\n- One\n\n");
    assert_eq!(unit.unwrap().kind, UnitKind::PdfContents);
    let (range, unit) = citation("#page:3").resolve_range(markdown, &units).unwrap();
    assert_eq!(&markdown[range], "## Page 3\n\nγ");
    assert_eq!(unit.unwrap().alignment_key, "page:3");
    assert_eq!(
        citation("#page:2")
            .resolve_range(markdown, &units)
            .unwrap_err()
            .kind(),
        "not_found"
    );
}

#[test]
fn pdf_document_tail_boundary_separates_orphan_form_fields_from_last_page() {
    let markdown = "## Contents\n\n- One\n\n## Page 1\n\nAlpha\n\n## Page 2\n\nBeta\n\n## Form Fields\n\n- **tier:** Gold";
    let tail_start = markdown.find("## Form Fields").unwrap();
    let hint = ProjectionUnitsHint::Pdf {
        pages: vec![
            (1, markdown.find("## Page 1").unwrap()),
            (2, markdown.find("## Page 2").unwrap()),
        ],
        document_tail_start: Some(tail_start),
    };
    let units = index_projection(markdown, &hint).unwrap();
    let (page2_range, page2_unit) = citation("#page:2").resolve_range(markdown, &units).unwrap();
    assert_eq!(page2_unit.unwrap().kind, UnitKind::PdfPage);
    assert_eq!(page2_range.end, tail_start);
    assert_eq!(&markdown[page2_range], "## Page 2\n\nBeta\n\n");
    let (tail_range, tail_unit) = citation("#tail").resolve_range(markdown, &units).unwrap();
    let tail_unit = tail_unit.unwrap();
    assert_eq!(tail_unit.kind, UnitKind::Document);
    assert_eq!(tail_unit.heading, "Form Fields");
    assert_eq!(tail_unit.alignment_key, "tail");
    assert_eq!(&markdown[tail_range], "## Form Fields\n\n- **tier:** Gold");

    let orphan_only = "## Form Fields\n\n- **tier:** Gold";
    let orphan_units = index_projection(
        orphan_only,
        &ProjectionUnitsHint::Pdf {
            pages: Vec::new(),
            document_tail_start: Some(0),
        },
    )
    .unwrap();
    assert_eq!(orphan_units.len(), 1);
    assert_eq!(orphan_units[0].locator, "tail");
    assert_eq!(orphan_units[0].kind, UnitKind::Document);

    let bad = index_projection(
        markdown,
        &ProjectionUnitsHint::Pdf {
            pages: vec![(1, markdown.find("## Page 1").unwrap())],
            document_tail_start: Some(markdown.find("Beta").unwrap()),
        },
    );
    assert_eq!(bad.unwrap_err().kind(), "integrity_mismatch");
}

fn local_snapshot<'input>(
    raw_bytes: &'input [u8],
    projected: &'input ProjectedRepresentation,
) -> CommitSnapshot<'input> {
    static RECIPE: ProjectionRecipe = ProjectionRecipe::PlainText { content_type: None };
    CommitSnapshot {
        origin_kind: OriginKind::LocalImport,
        requested_url: None,
        final_url: None,
        representation_url: None,
        status_code: None,
        content_type: None,
        strategy: "local_import",
        raw_bytes,
        recipe: &RECIPE,
        projected,
    }
}

fn document(content: &str) -> ProjectedRepresentation {
    ProjectedRepresentation {
        document: ExtractedDocument {
            content: content.into(),
            ..Default::default()
        },
        content_outcome: ContentOutcome::Complete,
        units_hint: ProjectionUnitsHint::Markdown,
        large_hydration_payload: false,
    }
}

fn initialize(
    state: &StateDirectory,
    max_snapshots: usize,
) -> (EvidenceStore, CollectionName, PathBuf) {
    let store = EvidenceStore::new(state.path()).unwrap();
    let name = CollectionName::parse("audit").unwrap();
    store
        .init_collection(
            &name,
            DEFAULT_MAX_TOTAL_BYTES,
            max_snapshots,
            McpAccess::None,
        )
        .unwrap();
    let path = state.path().join("evidence/audit");
    (store, name, path)
}

fn handle(name: &CollectionName, record: &SnapshotRecord) -> CitationHandle {
    CitationHandle {
        collection: name.clone(),
        snapshot_id: record.snapshot_id.clone(),
        locator: CitationLocator::Section(0),
        slice: None,
    }
}

#[test]
fn manifest_budgets_and_deduplicated_blob_garbage_collection() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 2);
    let projection = document("# Book\n\névidence");
    let raw = b"shared source";
    let first = store
        .commit_snapshot(&name, local_snapshot(raw, &projection))
        .unwrap();
    let second = store
        .commit_snapshot(&name, local_snapshot(raw, &projection))
        .unwrap();
    assert_ne!(first.snapshot_id, second.snapshot_id);
    let manifest = store.list_snapshots(&name).unwrap();
    assert_eq!(
        manifest.total_bytes,
        raw.len() as u64
            + manifest
                .snapshots
                .values()
                .map(|entry| entry.bytes_on_disk)
                .sum::<u64>()
    );
    assert_eq!(fs::read_dir(path.join("blobs")).unwrap().count(), 1);
    assert_eq!(
        store.list_collections().unwrap(),
        vec![super::ops::CollectionSummary::from(&manifest)]
    );
    assert_eq!(
        store
            .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 2, McpAccess::None)
            .unwrap(),
        manifest
    );
    assert_eq!(
        store
            .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 2, McpAccess::ReadOnly)
            .unwrap_err()
            .kind(),
        "invalid_input"
    );
    let prior_manifest = fs::read(path.join("manifest.json")).unwrap();
    let sequence_path = state.path().join("evidence/.locks/audit.sequence");
    let prior_sequence = fs::read(&sequence_path).unwrap();
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(b"not published", &projection))
            .unwrap_err()
            .kind(),
        "budget_exceeded"
    );
    assert_eq!(
        fs::read(path.join("manifest.json")).unwrap(),
        prior_manifest
    );
    assert_eq!(fs::read(sequence_path).unwrap(), prior_sequence);
    assert_eq!(fs::read_dir(path.join("blobs")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(path.join("snapshots")).unwrap().count(), 4);
    assert_eq!(
        store
            .read_citation(&handle(&name, &first), true)
            .unwrap()
            .passage(),
        projection.document.content
    );
    store.delete_snapshot(&name, &first.snapshot_id).unwrap();
    assert_eq!(
        store
            .read_verified_blob(&name, &first.acquired_sha256)
            .unwrap(),
        raw
    );
    assert_eq!(
        store
            .read_citation(&handle(&name, &second), true)
            .unwrap()
            .passage(),
        projection.document.content
    );
    store.delete_snapshot(&name, &second.snapshot_id).unwrap();
    assert_eq!(store.list_snapshots(&name).unwrap().total_bytes, 0);
    assert_eq!(fs::read_dir(path.join("blobs")).unwrap().count(), 0);
}

#[test]
fn byte_budget_preflight_creates_no_snapshot_files() {
    let state = StateDirectory::new();
    let store = EvidenceStore::new(state.path()).unwrap();
    let name = CollectionName::parse("audit").unwrap();
    store
        .init_collection(&name, 20, 2, McpAccess::None)
        .unwrap();
    let projection = document("# A");
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(b"data", &projection))
            .unwrap_err()
            .kind(),
        "budget_exceeded"
    );
    let path = state.path().join("evidence");
    assert_eq!(fs::read_dir(path.join("audit/blobs")).unwrap().count(), 0);
    assert_eq!(
        fs::read_dir(path.join("audit/snapshots")).unwrap().count(),
        0
    );
    assert!(!path.join(".locks/audit.sequence").exists());
}

#[test]
fn tampering_is_detected_and_blob_verification_is_optional() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 5);
    let raw = vec![b'a'; 2 * 64 * 1024 + 1];
    let record = store
        .commit_snapshot(&name, local_snapshot(&raw, &document("# Heading\n\ntext")))
        .unwrap();
    let handle = handle(&name, &record);
    let expected = IntegrityReport {
        record_verified: true,
        projection_verified: true,
        unit_verified: true,
        blob_verified: None,
    };
    assert_eq!(
        store.read_citation(&handle, false).unwrap().integrity,
        expected
    );
    assert_eq!(
        store.read_citation(&handle, true).unwrap().integrity,
        IntegrityReport {
            blob_verified: Some(true),
            ..expected
        }
    );
    let blob = path.join(format!("blobs/{}.blob", record.acquired_sha256));
    let metadata = path.join(format!("snapshots/{}.json", record.snapshot_id));
    let projection = path.join(format!("snapshots/{}.md", record.snapshot_id));
    for entry in [&metadata, &projection, &blob] {
        let original = fs::read(entry).unwrap();
        let mut altered = original.clone();
        *altered.last_mut().unwrap() ^= 1;
        fs::write(entry, altered).unwrap();
        assert_eq!(
            store.read_citation(&handle, true).unwrap_err().kind(),
            "integrity_mismatch"
        );
        if entry == &blob {
            assert!(store.read_citation(&handle, false).is_ok());
        }
        if entry == &blob || entry == &metadata {
            assert_eq!(
                store
                    .read_verified_blob(&name, &record.acquired_sha256)
                    .unwrap_err()
                    .kind(),
                "integrity_mismatch"
            );
        }
        fs::write(entry, original).unwrap();
    }
    let other = path.join("external-projection");
    fs::rename(&projection, &other).unwrap();
    symlink(&other, &projection).unwrap();
    assert_eq!(
        store.read_citation(&handle, false).unwrap_err().kind(),
        "integrity_mismatch"
    );
    fs::remove_file(&projection).unwrap();
    fs::hard_link(&other, &projection).unwrap();
    assert_eq!(
        store.read_citation(&handle, false).unwrap_err().kind(),
        "integrity_mismatch"
    );
    fs::remove_file(&other).unwrap();
    fs::set_permissions(&projection, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        store.read_citation(&handle, false).unwrap_err().kind(),
        "integrity_mismatch"
    );
    fs::set_permissions(&projection, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.read_citation(&handle, true).is_ok());
}

#[test]
fn writable_state_bootstrap_creates_multiple_missing_ancestors() {
    let state = StateDirectory::new();
    let root = state.path().join("a/b/c/state");
    drop(EvidenceStore::new(&root).unwrap());
    assert_eq!(fs::metadata(&root).unwrap().mode() & 0o7777, 0o700);
    assert!(EvidenceStore::open_existing(&root).unwrap().is_some());

    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        EvidenceStore::open_existing(&root),
        Err(EvidenceError::IntegrityMismatch(_))
    ));
    assert_eq!(fs::metadata(&root).unwrap().mode() & 0o7777, 0o755);
    crate::fs_private::ensure_private_dir(&root).unwrap();
    assert_eq!(fs::metadata(&root).unwrap().mode() & 0o7777, 0o700);
}

#[test]
fn state_open_rejects_leaf_symlinks_with_directory_suffixes() {
    let state = StateDirectory::new();
    let root = state.path().join("state");
    drop(EvidenceStore::new(&root).unwrap());
    let alias = state.path().join("alias");
    symlink(&root, &alias).unwrap();
    for suffix in ["", "/.", "/"] {
        let alias = PathBuf::from(format!("{}{suffix}", alias.display()));
        assert!(crate::fs_private::ensure_private_dir(&alias).is_err());
        assert!(matches!(
            EvidenceStore::new(&alias),
            Err(EvidenceError::IntegrityMismatch(_))
        ));
        assert!(matches!(
            EvidenceStore::open_existing(&alias),
            Err(EvidenceError::IntegrityMismatch(_))
        ));
    }
}

#[test]
fn staged_diff_releases_all_collection_locks() {
    use super::diff::{stage_diff, DiffReference, DiffTarget};

    let state = StateDirectory::new();
    let (store, first, _) = initialize(&state, 2);
    let second = CollectionName::parse("other").unwrap();
    store
        .init_collection(&second, DEFAULT_MAX_TOTAL_BYTES, 1, McpAccess::None)
        .unwrap();
    let url = "https://example.com/guide";
    let projection = document("# Guide\n\nVersioned text");
    let snapshot = || CommitSnapshot {
        requested_url: Some(url),
        ..local_snapshot(b"Versioned text", &projection)
    };
    store.commit_snapshot(&first, snapshot()).unwrap();
    let left = store.commit_snapshot(&first, snapshot()).unwrap();
    let right = store.commit_snapshot(&second, snapshot()).unwrap();
    for target in [
        DiffTarget::Pair {
            left: DiffReference::Snapshot {
                collection: second,
                snapshot_id: right.snapshot_id,
            },
            right: DiffReference::Snapshot {
                collection: first.clone(),
                snapshot_id: left.snapshot_id,
            },
        },
        DiffTarget::LatestForUrl {
            collection: first,
            url: url.into(),
        },
    ] {
        let staged = stage_diff(state.path(), target, true, McpAccess::None).unwrap();
        for name in ["audit", "other"] {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .open(state.path().join(format!("evidence/.locks/{name}.lock")))
                .unwrap();
            // SAFETY: the open file owns the descriptor for the duration of flock.
            let result = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        }
        drop(staged);
    }
}

#[tokio::test]
async fn reextracted_diff_resolves_the_archived_setext_partition_first() {
    use super::diff::{diff_evidence, DiffDetails, DiffTarget};
    use crate::fetch::ProjectionUnitStart;

    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 4);
    let beta = "# Beta\n\nArchived café.";
    let markdown = format!("# Lead\n\nMultiline\nSetext title\n======\n\n{beta}");
    let current_units = index_projection(&markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(current_units[1].heading, "Multiline Setext title");
    assert_eq!(current_units[2].heading, "Beta");

    for (key, duplicate_beta) in [("h:beta#0", false), ("sec:1", false), ("sec:1", true)] {
        let mut archived = document(&markdown);
        // Explicit spans reproduce the archival partition without running the
        // current Markdown heading scanner when writing the fixture.
        archived.units_hint = ProjectionUnitsHint::OpenApi {
            spans: vec![
                ProjectionUnitStart {
                    byte_start: 0,
                    heading: "Lead".into(),
                    alignment_key: "h:lead#0".into(),
                },
                ProjectionUnitStart {
                    byte_start: markdown.find(beta).unwrap(),
                    heading: "Beta".into(),
                    alignment_key: key.into(),
                },
            ],
        };
        let source = if duplicate_beta {
            format!("{markdown}\n\n{beta}")
        } else {
            markdown.clone()
        };
        let record = store
            .commit_snapshot(&name, local_snapshot(source.as_bytes(), &archived))
            .unwrap();
        let head_only = format!("cite:{name}/{}#sec:2", record.snapshot_id);
        let target = DiffTarget::Pair {
            left: head_only.parse().unwrap(),
            right: head_only.parse().unwrap(),
        };
        assert!(matches!(
            diff_evidence(state.path(), None, target, true, None).await,
            Err(EvidenceError::NotFound(citation)) if citation == head_only
        ));
        for (suffix, expected) in [("", beta), ("@8..22", "Archived café")] {
            let citation = format!("cite:{name}/{}#sec:1{suffix}", record.snapshot_id);
            let target = DiffTarget::Pair {
                left: citation.parse().unwrap(),
                right: citation.parse().unwrap(),
            };
            let output = diff_evidence(state.path(), None, target, true, None).await;
            if duplicate_beta {
                let error = output.unwrap_err();
                assert!(matches!(&error, EvidenceError::InvalidCitation(message)
                    if message.contains("no unique matching passage unit")));
                continue;
            }
            let output = output.unwrap();
            let DiffDetails::Passage {
                left_slice_sha256,
                right_slice_sha256,
                ..
            } = output.details
            else {
                panic!("expected a passage diff");
            };
            let expected_digest = crate::fetch::sha256_hex(expected.as_bytes());
            for (emitted, digest) in [
                (output.left_citation, left_slice_sha256),
                (output.right_citation, right_slice_sha256),
            ] {
                assert_eq!(emitted, citation);
                let read = ops::read_evidence_citation(
                    state.path(),
                    &emitted.parse().unwrap(),
                    ops::CitationOptions {
                        offset: 0,
                        max_bytes: None,
                        verify_blob: true,
                        structure: None,
                    },
                )
                .unwrap();
                assert_eq!(read.content, expected);
                assert_eq!(digest, expected_digest);
            }
        }
    }
}

#[tokio::test]
async fn reextracted_diff_preserves_slice_bytes_at_the_original_or_unique_shifted_offset() {
    use super::diff::{diff_evidence, DiffDetails, DiffTarget};

    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 4);
    let archived = document("# Beta\n\nana");
    for (body, maps) in [
        ("ana banana", true),
        ("shifted ana", true),
        ("banana", false),
        ("missing", false),
    ] {
        let source = format!("# Beta\n\n{body}");
        let record = store
            .commit_snapshot(&name, local_snapshot(source.as_bytes(), &archived))
            .unwrap();
        let citation = format!("cite:{name}/{}#sec:0@8..11", record.snapshot_id);
        let target = DiffTarget::Pair {
            left: citation.parse().unwrap(),
            right: citation.parse().unwrap(),
        };
        let output = diff_evidence(state.path(), None, target, true, None).await;
        if maps {
            let output = output.unwrap();
            assert_eq!(output.left_citation, citation);
            assert!(!output.passage_changed);
            let DiffDetails::Passage {
                left_slice_sha256, ..
            } = output.details
            else {
                panic!("expected a passage diff");
            };
            assert_eq!(left_slice_sha256, crate::fetch::sha256_hex(b"ana"));
        } else {
            assert!(
                matches!(output, Err(EvidenceError::InvalidCitation(message))
                if message.contains("no unique occurrence of the stored byte slice"))
            );
        }
    }
}

#[tokio::test]
async fn reextracted_diff_labels_comparison_bytes_absent_from_the_archive() {
    use super::diff::{diff_evidence, DiffDetails, DiffTarget};

    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 2);
    let archived = document("# Guide\n\nOriginal text.");
    let replayed = "# Guide\n\nCurrent text.";
    let left = store
        .commit_snapshot(&name, local_snapshot(replayed.as_bytes(), &archived))
        .unwrap();
    let right = store
        .commit_snapshot(
            &name,
            local_snapshot(archived.document.content.as_bytes(), &archived),
        )
        .unwrap();
    let left = format!("{name}/{}", left.snapshot_id);
    let right = format!("{name}/{}", right.snapshot_id);
    let target = |left: &str, right: &str| DiffTarget::Pair {
        left: left.parse().unwrap(),
        right: right.parse().unwrap(),
    };

    let passage = diff_evidence(
        state.path(),
        None,
        target(
            &format!("cite:{left}#sec:0"),
            &format!("cite:{right}#sec:0"),
        ),
        true,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        passage.left_citation,
        format!("{left}#sec:0 (re-extracted only)")
    );
    assert_eq!(passage.right_citation, format!("cite:{right}#sec:0"));
    assert!(passage.passage_changed);
    let DiffDetails::Passage {
        left_slice_sha256, ..
    } = passage.details
    else {
        panic!("expected passage diff");
    };
    assert_eq!(
        left_slice_sha256,
        crate::fetch::sha256_hex(replayed.as_bytes())
    );

    let snapshot = diff_evidence(state.path(), None, target(&left, &right), true, None)
        .await
        .unwrap();
    assert_eq!(
        snapshot.left_citation,
        format!("{left}#doc (re-extracted only)")
    );
    assert_eq!(snapshot.right_citation, format!("cite:{right}#doc"));
    let DiffDetails::Snapshot { changed_units, .. } = snapshot.details else {
        panic!("expected snapshot diff");
    };
    assert_eq!(changed_units.len(), 1);
    assert_eq!(changed_units[0].left.citation, passage.left_citation);
    assert_eq!(changed_units[0].right.citation, passage.right_citation);
}

#[test]
fn search_snippets_include_tail_identifier_subtokens() {
    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 4);
    for (delimiter, tail) in [
        ("/", "tailmarker"),
        ("_", "tailmarker"),
        ("-", "tailmarker"),
        ("", "Tailmarker"),
    ] {
        let content = format!(
            "café /{}{}{}\n\n{}",
            "x".repeat(420),
            delimiter,
            tail,
            "z".repeat(320)
        );
        assert!(content.find(tail).unwrap() > 400);
        store
            .commit_snapshot(
                &name,
                local_snapshot(content.as_bytes(), &document(&content)),
            )
            .unwrap();
    }
    let results =
        super::search::search_evidence_collection(state.path(), &name, "tailmarker", 4, None)
            .unwrap();
    assert_eq!(results.total_matches, 4);
    for hit in results.matches {
        assert_eq!(hit.snippet.len(), 320);
        assert!(
            hit.snippet.to_ascii_lowercase().contains("tailmarker"),
            "{}",
            hit.snippet
        );
    }
}

#[test]
fn directory_and_lock_symlinks_are_rejected() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 1);
    let snapshots = path.join("snapshots");
    let moved = path.join("moved");
    fs::rename(&snapshots, &moved).unwrap();
    symlink(&moved, &snapshots).unwrap();
    assert_eq!(
        store.list_snapshots(&name).unwrap_err().kind(),
        "integrity_mismatch"
    );
    let lock = state.path().join("evidence/.locks/audit.lock");
    fs::remove_file(&lock).unwrap();
    symlink(state.path().join("evidence/.locks/_registry.lock"), &lock).unwrap();
    assert_eq!(
        store.list_snapshots(&name).unwrap_err().kind(),
        "integrity_mismatch"
    );
}

#[test]
fn external_lock_and_sequence_survive_delete_and_recreate() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 5);
    let projection = document("# A\nA");
    let first = store
        .commit_snapshot(&name, local_snapshot(b"data", &projection))
        .unwrap();
    let lock_path = state.path().join("evidence/.locks/audit.lock");
    let old_lock = fs::metadata(&lock_path).unwrap();
    {
        let _reader = store.lock_collection(&name).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        // SAFETY: the opened lock file owns this FD throughout the flock call.
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    store.delete_collection(&name).unwrap();
    assert!(!path.exists());
    assert_eq!(fs::metadata(&lock_path).unwrap().ino(), old_lock.ino());
    assert!(store.list_collections().unwrap().is_empty());
    store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 5, McpAccess::None)
        .unwrap();
    let second = store
        .commit_snapshot(&name, local_snapshot(b"data", &projection))
        .unwrap();
    assert_ne!(first.snapshot_id, second.snapshot_id);
    assert_eq!(
        store
            .read_citation(&handle(&name, &first), false)
            .unwrap_err()
            .kind(),
        "not_found"
    );
    assert_eq!(fs::metadata(lock_path).unwrap().ino(), old_lock.ino());
    let other = CollectionName::parse("a").unwrap();
    store
        .init_collection(&other, DEFAULT_MAX_TOTAL_BYTES, 5, McpAccess::None)
        .unwrap();
    let (earlier, later) = store.lock_two_collections(&name, &other).unwrap();
    assert_eq!(earlier.manifest().collection, other);
    assert_eq!(later.unwrap().manifest().collection, name);
    assert!(store
        .lock_two_collections(&name, &name)
        .unwrap()
        .1
        .is_none());
}

fn orphan(path: &Path) {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(b"crashed write")
        .unwrap();
}

#[test]
fn recovery_verifies_all_members_before_collecting_orphans() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 5);
    let projection = document("# Doc\n\nFirst version");
    let record = store
        .commit_snapshot(&name, local_snapshot(b"committed", &projection))
        .unwrap();
    let orphans = [
        path.join(".tmp-orphan"),
        path.join("snapshots/.tmp-orphan"),
        path.join(format!("snapshots/{SNAPSHOT}.json")),
        path.join(format!("blobs/{}.blob", "0".repeat(64))),
    ];
    for entry in &orphans {
        orphan(entry);
    }
    let referenced = path.join(format!("snapshots/{}.json", record.snapshot_id));
    let saved = fs::read(&referenced).unwrap();
    fs::remove_file(&referenced).unwrap();
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(b"new", &projection))
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );
    assert!(orphans.iter().all(|entry| entry.exists()));
    orphan(&referenced);
    fs::write(&referenced, saved).unwrap();
    let blob = path.join(format!("blobs/{}.blob", record.acquired_sha256));
    fs::write(&blob, b"corrupted").unwrap();
    assert_eq!(
        store
            .delete_snapshot(&name, &record.snapshot_id)
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );
    assert!(orphans.iter().all(|entry| entry.exists()));
    fs::write(&blob, b"committed").unwrap();
    let manifest_file = path.join("manifest.json");
    let mut manifest = store.list_snapshots(&name).unwrap();
    let original_total = manifest.total_bytes;
    manifest.total_bytes = 0;
    fs::write(manifest_file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 5, McpAccess::None)
        .is_err());
    assert!(orphans.iter().all(|entry| entry.exists()));
    purge(&state, &name, SNAPSHOT);
    purge(&state, &name, &"0".repeat(64));
    let repaired = store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 5, McpAccess::None)
        .unwrap();
    assert!(orphans.iter().all(|entry| !entry.exists()));
    assert_eq!(repaired.total_bytes, original_total);
    assert!(store.read_citation(&handle(&name, &record), true).is_ok());
}

#[test]
fn long_markdown_headings_produce_bounded_readable_citation_metadata() {
    let state = StateDirectory::new();
    let (store, collection, _) = initialize(&state, 2);
    let mut markdown = format!("# {}\n", "é".repeat(32 * 1024));
    for index in 0..1_000 {
        use std::fmt::Write;
        writeln!(markdown, "## Section {index}\n\nContents.\n").unwrap();
    }
    let projection = document(&markdown);
    let record = store
        .commit_snapshot(
            &collection,
            local_snapshot(markdown.as_bytes(), &projection),
        )
        .unwrap();
    assert_eq!(record.units.len(), 1_001);
    assert_eq!(
        record.projected_sha256,
        crate::fetch::sha256_hex(markdown.as_bytes())
    );
    for unit in &record.units {
        assert!(unit.heading.len() <= 256);
        assert!(unit.heading_path.len() <= 16);
        assert!(
            unit.heading.len()
                + unit.heading_path.iter().map(String::len).sum::<usize>()
                + unit.alignment_key.len()
                <= 2_048
        );
        assert_eq!(
            unit.unit_sha256,
            crate::fetch::sha256_hex(&markdown.as_bytes()[unit.byte_start..unit.byte_end])
        );
    }

    for locator in [CitationLocator::Section(0), CitationLocator::Section(1_000)] {
        let citation = CitationHandle {
            collection: collection.clone(),
            snapshot_id: record.snapshot_id.clone(),
            locator,
            slice: None,
        };
        let read = ops::read_evidence_citation(
            state.path(),
            &citation,
            super::ops::CitationOptions {
                max_bytes: Some(32),
                verify_blob: true,
                ..Default::default()
            },
        )
        .unwrap();
        let result = crate::mcp::fit_structured_evidence_read_for_test(read).unwrap();
        let header = result["content"][0]["text"].as_str().unwrap();
        let metadata: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(metadata["citation"], citation.to_string());
        assert!(header.len() <= 65_536);
    }
}

#[test]
fn index_preserves_setext_boundaries_and_empty_atx_headings() {
    let markdown =
        "# First\nSetext\ncontinuation\n======\n#\n\n    # Code\n\n```\n## Fenced\n```\n";
    let units = index_projection(markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(
        units
            .iter()
            .map(|unit| unit.heading.as_str())
            .collect::<Vec<_>>(),
        ["First", "Setext continuation", ""]
    );
    assert_eq!(
        &markdown[units[1].byte_start..units[1].byte_end],
        "Setext\ncontinuation\n======\n"
    );
    assert!(markdown[units[2].byte_start..].starts_with("#\n"));
}

#[test]
fn inline_setext_headings_share_outline_and_evidence_boundaries() {
    let markdown = "# First\n\n<em>Inline title</em>\n===\n\n<code>api</code>\n---\n\n<a href=\"https://example.com\">Title</a>\n===\n\nA | B\n---\n\n<DIV>Block</DIV>\n===\n\n<!-- comment -->\n===\n\n| Table cell |\n===";
    let headings = [
        "<em>Inline title</em>",
        "<code>api</code>",
        "<a href=\"https://example.com\">Title</a>",
        "A | B",
    ];
    let outline = crate::extract::extract_outline(markdown);
    let units = index_projection(markdown, &ProjectionUnitsHint::Markdown).unwrap();
    assert_eq!(
        outline.content.lines().count(),
        headings.len() + 1,
        "{}",
        outline.content
    );
    assert_eq!(units.len(), headings.len() + 1);
    for (unit, heading) in units[1..].iter().zip(headings) {
        assert!(markdown[unit.byte_start..unit.byte_end].starts_with(heading));
    }
    for title in ["Inline title", "api", "Title", "A | B"] {
        assert!(outline.content.contains(title), "{}", outline.content);
    }
}

#[test]
fn legacy_mcp_access_requires_explicit_initialization_to_publish() {
    let state = StateDirectory::new();
    let name = CollectionName::parse("legacy").unwrap();
    let index = state.path().join("evidence/.locks/_mcp_exposed.json");
    let store = EvidenceStore::new(state.path()).unwrap();
    store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 4, McpAccess::ReadWrite)
        .unwrap();
    // Older stores held the access value only in the collection manifest.
    fs::remove_file(&index).unwrap();
    drop(store);

    let check_denied = || {
        let result = ops::list_evidence_with_access(state.path(), Some(&name), McpAccess::ReadOnly);
        assert!(matches!(result, Err(EvidenceError::AccessDenied(_))));
    };
    check_denied();
    drop(EvidenceStore::new(state.path()).unwrap());
    assert_eq!(fs::read(&index).unwrap(), b"{}");
    check_denied();

    let output = ops::init_collection(
        state.path(),
        &name,
        DEFAULT_MAX_TOTAL_BYTES,
        4,
        McpAccess::ReadWrite,
    )
    .unwrap();
    assert!(!output.created);
    let grants: serde_json::Value = serde_json::from_slice(&fs::read(index).unwrap()).unwrap();
    assert_eq!(grants, serde_json::json!({"legacy": "read_write"}));
    let reopened = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    assert!(reopened
        .lock_collection_with_access(&name, McpAccess::ReadWrite)
        .is_ok());
}

#[test]
fn schema_one_record_over_four_mib_remains_readable_and_deletable() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 2);
    let markdown = format!("# {}\n\ntext", "a".repeat(5 * 1024 * 1024));
    let mut record = store
        .commit_snapshot(
            &name,
            local_snapshot(b"source", &document("# Short\n\ntext")),
        )
        .unwrap();

    // Recreate a v1 record written before heading metadata and JSON were capped.
    let mut manifest = store.list_snapshots(&name).unwrap();
    let entry = manifest
        .snapshots
        .get_mut(record.snapshot_id.as_str())
        .unwrap();
    record.schema_version = 1;
    record.extractor_version = "pleb-extract-e8".into();
    record.capture_seq = None;
    record.structure = None;
    entry.capture_seq = None;
    entry.structure_sha256 = None;
    record.units[0].heading = "a".repeat(5 * 1024 * 1024);
    record.units[0].heading_path = vec![record.units[0].heading.clone()];
    record.units[0].byte_end = markdown.len();
    record.units[0].unit_sha256 = crate::fetch::sha256_hex(markdown.as_bytes());
    record.unit_index_sha256 = unit_index_sha256(&record.units);
    record.projected_sha256 = record.units[0].unit_sha256.clone();
    record.projected_bytes = markdown.len() as u64;
    let bytes = serde_json::to_vec(&record).unwrap();
    assert!(bytes.len() > 4 * 1024 * 1024);
    let snapshots = path.join("snapshots");
    fs::write(
        snapshots.join(format!("{}.json", record.snapshot_id)),
        &bytes,
    )
    .unwrap();
    fs::write(
        snapshots.join(format!("{}.md", record.snapshot_id)),
        &markdown,
    )
    .unwrap();
    entry.record_sha256 = crate::fetch::sha256_hex(&bytes);
    entry.projected_sha256 = record.projected_sha256.clone();
    entry.bytes_on_disk = bytes.len() as u64 + record.projected_bytes;
    manifest.total_bytes = entry.bytes_on_disk + record.source_bytes;
    fs::write(
        path.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();

    assert_eq!(
        store
            .read_citation(&handle(&name, &record), true)
            .unwrap()
            .passage(),
        markdown
    );
    store.delete_collection(&name).unwrap();
    assert!(!path.exists());
}

#[test]
fn retry_finishes_retired_collection_delete_and_hides_its_exposure() {
    let state = StateDirectory::new();
    let store = EvidenceStore::new(state.path()).unwrap();
    let name = CollectionName::parse("retired").unwrap();
    store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 4, McpAccess::ReadWrite)
        .unwrap();
    let evidence = state.path().join("evidence");
    let retired = evidence.join(".tmp-delete-retired");
    fs::rename(evidence.join("retired"), &retired).unwrap();
    assert!(matches!(
        ops::list_evidence_with_access(state.path(), None, McpAccess::ReadOnly).unwrap(),
        ops::ListOutput::Collections { collections } if collections.is_empty()
    ));
    store.delete_collection(&name).unwrap();
    assert!(!retired.exists());
    assert_eq!(
        fs::read(evidence.join(".locks/_mcp_exposed.json")).unwrap(),
        b"{}"
    );
    assert!(evidence.join(".locks/retired.lock").exists());
}

#[test]
fn commit_rejects_a_record_that_exceeds_the_cumulative_json_limit() {
    let state = StateDirectory::new();
    let (store, collection, _) = initialize(&state, 2);
    let markdown = format!("# {}\ncontent\n", "\x01".repeat(256)).repeat(1_500);
    let projection = document(&markdown);
    let error = store
        .commit_snapshot(
            &collection,
            local_snapshot(markdown.as_bytes(), &projection),
        )
        .unwrap_err();
    assert!(matches!(error, EvidenceError::BudgetExceeded(_)));
    assert!(store
        .list_snapshots(&collection)
        .unwrap()
        .snapshots
        .is_empty());
}

#[test]
fn snippet_citation_requires_a_valid_slice() {
    let collection = CollectionName::parse("audit").unwrap();
    let snapshot = SnapshotId::parse(SNAPSHOT).unwrap();
    let slice = ByteSlice { start: 3, end: 12 };
    for locator in [
        CitationLocator::Doc,
        CitationLocator::Toc,
        CitationLocator::Tail,
        CitationLocator::Section(0),
        CitationLocator::Page(2),
    ] {
        let raw = format!("cite:{collection}/{snapshot}#{locator}@3..12");
        let constructed =
            SnippetCitation::new(collection.clone(), snapshot.clone(), locator, slice).unwrap();
        let parsed: SnippetCitation = raw.parse().unwrap();
        assert_eq!(parsed, constructed);
        assert_eq!(parsed.slice(), slice);
        assert_eq!(parsed.to_string(), raw);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), raw);
        assert_eq!(
            serde_json::from_value::<SnippetCitation>(serde_json::json!(raw)).unwrap(),
            parsed
        );
        assert_eq!(parsed.as_handle(), &CitationHandle::parse(&raw).unwrap());
        assert_eq!(parsed.clone().into_handle(), *parsed.as_handle());
    }
    for fragment in [
        "",
        "#doc",
        "#page:0@3..12",
        "#invalid@3..12",
        "#doc@3..3",
        "#doc@12..3",
        "#doc@0..x",
        "#doc@3..12\n",
    ] {
        let raw = format!("cite:{collection}/{snapshot}{fragment}");
        assert!(matches!(
            SnippetCitation::parse(&raw),
            Err(EvidenceError::InvalidCitation(_))
        ));
        assert!(serde_json::from_value::<SnippetCitation>(serde_json::json!(raw)).is_err());
    }
    for (locator, slice) in [
        (CitationLocator::Page(0), slice),
        (CitationLocator::Doc, ByteSlice { start: 3, end: 3 }),
        (CitationLocator::Doc, ByteSlice { start: 4, end: 3 }),
    ] {
        assert!(matches!(
            SnippetCitation::new(collection.clone(), snapshot.clone(), locator, slice),
            Err(EvidenceError::InvalidCitation(_))
        ));
    }
}

#[test]
fn snippet_windows_match_the_exhaustive_interval_oracle() {
    use super::search::select_snippet_window;
    use crate::extract::focus::for_each_term_span;
    use std::cmp::Reverse;

    fn oracle(
        passage: &str,
        occurrences: &[(usize, usize, usize)],
        maximum: usize,
    ) -> (String, Option<(usize, usize)>) {
        if maximum == 0 || occurrences.is_empty() {
            return (String::new(), None);
        }

        let term_count = occurrences.iter().map(|occ| occ.2).max().unwrap() + 1;
        let mut best = None;
        // Enumerate every interval. For each start, bucket each term's earliest
        // fully contained endpoint so extending one byte updates coverage in O(1).
        for start in 0..passage.len() {
            let mut first_ends = vec![usize::MAX; term_count];
            for &(begin, end, term) in occurrences {
                if begin >= start {
                    first_ends[term] = first_ends[term].min(end);
                }
            }
            let mut additions = vec![0; passage.len() + 1];
            for end in first_ends.into_iter().filter(|&end| end != usize::MAX) {
                additions[end] += 1;
            }
            let mut distinct = 0;
            let end_limit = start.saturating_add(maximum).min(passage.len());
            for (end, count) in additions
                .iter()
                .enumerate()
                .take(end_limit + 1)
                .skip(start + 1)
            {
                distinct += count;
                if distinct != 0 {
                    let rank = (Reverse(distinct), end - start, start);
                    best = Some(best.map_or(rank, |previous| rank.min(previous)));
                }
            }
        }
        let start = match best {
            Some((_, length, start)) => start.saturating_sub((maximum - length) / 4),
            None => occurrences.iter().map(|occ| occ.0).min().unwrap(),
        };
        let start = (start..=passage.len())
            .find(|&index| passage.is_char_boundary(index))
            .unwrap();
        let end = (start..=start.saturating_add(maximum).min(passage.len()))
            .rev()
            .find(|&index| passage.is_char_boundary(index))
            .unwrap();
        // The optimal interval stays intact. Trim partial context words
        // independently on either side within the 16-byte snap radius.
        let mut start = start;
        let mut end = end;
        if let Some((_, length, first)) = best {
            let word = |c: char| !c.is_whitespace() && !c.is_ascii_punctuation();
            let mid_word = |i| passage[..i].ends_with(word) && passage[i..].starts_with(word);
            let original = start..end;
            while start < first && mid_word(start) {
                start += passage[start..].chars().next().unwrap().len_utf8();
            }
            while end > first + length && mid_word(end) {
                end -= passage[..end].chars().next_back().unwrap().len_utf8();
            }
            if start - original.start > 16 || mid_word(start) {
                start = original.start;
            }
            if original.end - end > 16 || mid_word(end) {
                end = original.end;
            }
        }
        let trimmed = passage[start..end].trim();
        if trimmed.is_empty() {
            (String::new(), None)
        } else {
            let begin = trimmed.as_ptr() as usize - passage.as_ptr() as usize;
            (trimmed.to_owned(), Some((begin, begin + trimmed.len())))
        }
    }

    for (passage, terms) in [
        ("aa_aa_cc_aa", vec!["aa", "cc", "aa_aa_cc_aa"]),
        ("aa_aa_cc_aa", vec!["aa", "cc"]),
        ("aa aa before a distant bb_cc aa", vec!["aa", "bb", "cc"]),
        ("aa ... bb    bb aa", vec!["aa", "bb"]),
        ("aa bb    bb aa", vec!["aa", "bb"]),
        ("oversized", vec!["oversized"]),
        ("  🚀中文é aa 船 café bb 🚲  ", vec!["aa", "bb", "caf"]),
        ("🚀中文", vec!["absent"]),
    ] {
        let mut occurrences = Vec::new();
        for_each_term_span(passage, |start, end, term| {
            if let Some(index) = terms.iter().position(|&query| query == term) {
                occurrences.push((start, end, index));
            }
        });
        // Exercise duplicate and unsorted input as well as nested tokenizer spans.
        occurrences.extend_from_within(..);
        occurrences.reverse();
        for maximum in (0..=passage.len() + 4).chain([usize::MAX]) {
            let actual = select_snippet_window(passage, &occurrences, maximum);
            assert_eq!(
                actual,
                oracle(passage, &occurrences, maximum),
                "{passage:?}, {maximum} bytes"
            );
            assert_eq!(actual.0.is_empty(), actual.1.is_none());
            if let Some((start, end)) = actual.1 {
                assert!(passage.is_char_boundary(start) && passage.is_char_boundary(end));
                assert!(start < end && end <= passage.len());
                assert_eq!(&passage[start..end], actual.0);
                assert!(actual.0.len() <= maximum);
            }
        }
    }

    assert_eq!(
        select_snippet_window(
            "aa_aa_cc_aa",
            &[(0, 11, 0), (0, 2, 1), (3, 5, 1), (6, 8, 2), (9, 11, 1)],
            5
        ),
        ("aa_cc".into(), Some((3, 8)))
    );
}

fn verify_search_ranking_and_reads(snapshot_count: usize, units_per_snapshot: usize) {
    use super::search::{search_snapshots, MatchOutcome};
    use crate::extract::focus::tokenize_terms;
    use std::collections::{BTreeMap, BTreeSet};

    let state = StateDirectory::new();
    let (store, collection, _) = initialize(&state, snapshot_count);
    for snapshot in 0..snapshot_count {
        let mut content =
            format!("# Preface\n\nArchive {snapshot} describes unrelated material.\n");
        for unit in 0..units_per_snapshot {
            let section = match unit {
                0 if snapshot < 2 => "## omega\n\nomega omega omega omega alpha omega omega\n",
                1 if snapshot < 2 => "### Details\n\nomega omega omega omega alpha omega omega\n",
                0 => "## omega\n\nomega alpha omega\n",
                1 => "### Details\n\nalpha omega\n",
                2 => "### Heading only\n\nalpha record\n",
                3 if snapshot < 2 => "## alpha omega\n\nalpha omega omega omega\n",
                _ => "## Record\n\nDocumenting a longer passage for alpha and archive tests.\n",
            };
            content.push_str(section);
        }
        store
            .commit_snapshot(
                &collection,
                local_snapshot(content.as_bytes(), &document(&content)),
            )
            .unwrap();
    }

    let locked = store.lock_collection(&collection).unwrap();
    let manifest = locked.manifest();
    let mut units = Vec::new();
    let mut expected_scan = Vec::new();
    for id in manifest.snapshots.keys() {
        let id = SnapshotId::parse(id).unwrap();
        let read = locked.read_snapshot_and_projection(&id, false).unwrap();
        expected_scan.push(id.to_string());
        for (index, unit) in read.record.units.iter().enumerate() {
            let passage = &read.projection[unit.byte_start..unit.byte_end];
            units.push((
                id.clone(),
                index,
                unit.clone(),
                tokenize_terms(passage),
                passage.contains("omega alpha omega"),
            ));
        }
    }
    let count = units.len() as f64;
    let average_length = units.iter().map(|unit| unit.3.len()).sum::<usize>() as f64 / count;
    let query = ["alpha", "omega"];
    let mut expected = Vec::new();
    for (id, index, unit, tokens, exact) in &units {
        let matching: Vec<_> = tokens
            .iter()
            .map(String::as_str)
            .filter(|token| query.contains(token))
            .collect();
        if matching.is_empty() {
            continue;
        }
        let mut seen = BTreeSet::new();
        let mut score = 0.0;
        for &term in &matching {
            if seen.insert(term) {
                let frequency = matching.iter().filter(|&&token| token == term).count() as f64;
                let df = units
                    .iter()
                    .filter(|unit| unit.3.iter().any(|token| token == term))
                    .count() as f64;
                let idf = (1.0 + (count - df + 0.5) / (df + 0.5)).ln();
                score += idf * (frequency * 2.5)
                    / (frequency + 1.5 * (0.25 + 0.75 * tokens.len() as f64 / average_length));
            }
        }
        let heading_tokens =
            tokenize_terms(&format!("{} {}", unit.heading, unit.heading_path.join(" ")));
        if heading_tokens
            .iter()
            .any(|token| seen.contains(token.as_str()))
        {
            score *= 1.6;
        }
        if *exact {
            score += 1000.;
        }
        let score = (score * 1_000_000.0).round() / 1_000_000.0;
        expected.push((id, *index, &unit.locator, score));
    }
    expected.sort_by(|a, b| b.3.total_cmp(&a.3).then(a.0.cmp(b.0)).then(a.1.cmp(&b.1)));

    let search = |query, limit, maximum| {
        let mut reads = Vec::new();
        let output = search_snapshots(manifest, query, limit, maximum, &mut |id| {
            reads.push(id.to_string());
            locked.read_snapshot_and_projection(id, false)
        })
        .unwrap();
        (output, reads)
    };
    let (absent, reads) = search("unfindable", 5, None);
    assert_eq!(absent.match_outcome, MatchOutcome::NoMatch);
    assert_eq!(absent.total_matches, 0);
    assert!(absent.matches.is_empty());
    assert_eq!(reads, expected_scan);

    let limit = if expected.len() <= 50 {
        expected.len()
    } else {
        5
    };
    let (actual, reads) = search("omega alpha omega", limit, Some(24));
    assert_eq!(actual.match_outcome, MatchOutcome::Matched);
    assert_eq!(actual.searched_snapshots, snapshot_count);
    assert_eq!(actual.searched_units, units.len());
    assert_eq!(actual.total_matches, snapshot_count * units_per_snapshot);
    assert_eq!(actual.total_matches, expected.len());
    assert_eq!(actual.matches.len(), limit);
    for (hit, &(id, _, locator, score)) in actual.matches.iter().zip(&expected) {
        assert_eq!(
            (&hit.snapshot_id, &hit.locator, hit.score),
            (id, locator, score)
        );
        let snippet = hit.snippet_citation.as_ref().unwrap();
        let read = locked.read_snapshot_and_projection(id, false).unwrap();
        let (range, _) = snippet
            .as_handle()
            .resolve_range(&read.projection, &read.record.units)
            .unwrap();
        assert_eq!(&read.projection[range], hit.snippet);
        assert!(hit.snippet.len() <= 24);
    }
    assert_eq!(&reads[..snapshot_count], &expected_scan);
    if expected.len() <= 128 {
        assert_eq!(reads.len(), snapshot_count);
        let (empty_snippets, reads) = search("alpha", limit, Some(0));
        assert_eq!(reads, expected_scan);
        assert!(empty_snippets
            .matches
            .iter()
            .all(|hit| hit.snippet.is_empty()
                && hit.snippet_citation.is_none()
                && serde_json::to_value(hit).unwrap().get("snippet_citation")
                    == Some(&serde_json::Value::Null)));
    } else {
        let distinct_winners: BTreeSet<_> = actual
            .matches
            .iter()
            .map(|hit| hit.snapshot_id.as_str())
            .collect();
        assert!((2..limit).contains(&distinct_winners.len()));
        let reread_counts =
            reads[snapshot_count..]
                .iter()
                .fold(BTreeMap::new(), |mut counts, id| {
                    *counts.entry(id.as_str()).or_insert(0) += 1;
                    counts
                });
        assert!(reread_counts
            .keys()
            .copied()
            .eq(distinct_winners.iter().copied()));
        assert!(reread_counts.values().all(|&count| count == 1));
        assert_eq!(reads.len(), snapshot_count + distinct_winners.len());
        assert!(reads.len() <= snapshot_count + limit && reads.len() < 2 * snapshot_count);
    }
}

#[test]
fn evidence_search_matches_reference_bm25_with_one_read_per_snapshot_at_the_inline_cap() {
    verify_search_ranking_and_reads(4, 8);
    verify_search_ranking_and_reads(16, 8);
}

#[test]
fn evidence_search_matches_reference_bm25_and_rereads_only_distinct_winning_snapshots() {
    verify_search_ranking_and_reads(15, 10);
}

#[test]
fn streaming_snippet_selector_handles_large_repetitive_passage_with_bounded_window() {
    use super::search::search_snapshots;

    let state = StateDirectory::new();
    let (store, collection, _) = initialize(&state, 1);
    let mut content = String::from("# Repetitive\n\n");
    for _ in 0..262_144 {
        content.push_str("aa ");
    }
    content.push_str("tail aa bb end\n");
    store
        .commit_snapshot(
            &collection,
            local_snapshot(content.as_bytes(), &document(&content)),
        )
        .unwrap();

    let locked = store.lock_collection(&collection).unwrap();
    let output = search_snapshots(locked.manifest(), "aa bb", 5, Some(24), &mut |id| {
        locked.read_snapshot_and_projection(id, false)
    })
    .unwrap();
    assert_eq!(output.matches.len(), 1);
    let hit = &output.matches[0];
    assert!(hit.snippet.contains("aa bb"), "{:?}", hit.snippet);
    assert!(hit.snippet.len() <= 24);
    let snippet_citation = hit.snippet_citation.as_ref().unwrap();
    let read = locked
        .read_snapshot_and_projection(&hit.snapshot_id, false)
        .unwrap();
    let (range, _) = snippet_citation
        .as_handle()
        .resolve_range(&read.projection, &read.record.units)
        .unwrap();
    assert_eq!(&read.projection[range], hit.snippet);
}

#[test]
fn evidence_search_replays_exact_unicode_match_ranges() {
    use super::search::search_snapshots;

    let state = StateDirectory::new();
    let (store, collection, _) = initialize(&state, 1);
    let content = "# Manual\n\n東京都の資料\n\nİ: Straße, groẞ; CAFÉ; МОСКВА; api東京Client.\n\n## Isolated\n\n東";
    let mut spans = Vec::new();
    crate::extract::focus::for_each_term_span(content, |start, end, term| {
        if matches!(term, "東京" | "i\u{307}" | "groß") {
            spans.push((&content[start..end], term.to_owned()));
        }
    });
    assert_eq!(
        spans,
        [
            ("東京", "東京".into()),
            ("İ", "i\u{307}".into()),
            ("groẞ", "groß".into()),
            ("東京", "東京".into()),
        ]
    );
    store
        .commit_snapshot(
            &collection,
            local_snapshot(content.as_bytes(), &document(content)),
        )
        .unwrap();

    let locked = store.lock_collection(&collection).unwrap();
    let output = search_snapshots(locked.manifest(), "東京湾", 5, None, &mut |id| {
        locked.read_snapshot_and_projection(id, false)
    })
    .unwrap();
    assert!(output.matches.is_empty());

    let long_query = "東京湾の水";
    assert_eq!(
        crate::extract::focus::tokenize_query_terms(long_query),
        ["東京", "京湾", "湾の", "の水"]
    );
    let output = search_snapshots(locked.manifest(), long_query, 5, None, &mut |id| {
        locked.read_snapshot_and_projection(id, false)
    })
    .unwrap();
    assert_eq!(output.matches.len(), 1);
    assert!(output.matches[0].snippet.contains("東京"));

    for (query, expected) in [
        ("api", "api"),
        ("client", "Client"),
        ("東京", "東京"),
        ("東京都の", "東京都の"),
        ("İ", "İ"),
        ("straße", "Straße"),
        ("groß", "groẞ"),
        ("café", "CAFÉ"),
        ("москва", "МОСКВА"),
        ("api東京client", "api東京Client"),
    ] {
        let output = search_snapshots(
            locked.manifest(),
            query,
            5,
            Some(expected.len()),
            &mut |id| locked.read_snapshot_and_projection(id, false),
        )
        .unwrap();
        assert_eq!(output.matches.len(), 1, "{query}");
        let hit = &output.matches[0];
        assert_eq!(hit.snippet, expected, "{query}");
        let read = locked
            .read_snapshot_and_projection(&hit.snapshot_id, false)
            .unwrap();
        let (range, _) = hit
            .snippet_citation
            .as_ref()
            .unwrap()
            .as_handle()
            .resolve_range(&read.projection, &read.record.units)
            .unwrap();
        assert_eq!(range.start, content.find(expected).unwrap(), "{query}");
        assert_eq!(&read.projection[range], expected, "{query}");
    }
}

#[test]
fn corrupted_evidence_collection_remains_deletable() {
    let state = StateDirectory::new();
    let store = EvidenceStore::new(state.path()).unwrap();
    let name = CollectionName::parse("broken").unwrap();
    store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 10, McpAccess::None)
        .unwrap();
    let projection = document("# Title\n\nEvidence body.");
    let record = store
        .commit_snapshot(
            &name,
            local_snapshot(b"# Title\n\nEvidence body.", &projection),
        )
        .unwrap();
    let blob_path = state
        .path()
        .join("evidence/broken/blobs")
        .join(format!("{}.blob", record.acquired_sha256));
    fs::write(&blob_path, b"corrupted bytes").unwrap();

    // Deleting the entire collection must succeed even when a stored blob is corrupted.
    store.delete_collection(&name).unwrap();
    assert!(!state.path().join("evidence/broken").exists());
    assert!(store.list_collections().unwrap().is_empty());
}

#[test]
fn rustdoc_json_preview_leaves_all_207_units_replayable() {
    use std::fmt::Write;
    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 1);
    let mut markdown = String::from("# [Mutex](https://example.com/Mutex)\\<T\\>\n");
    for index in 1..207 {
        writeln!(
            markdown,
            "## [clear\\_poison{index}](https://example.com/{})\n\nText.\n",
            "x".repeat(300)
        )
        .unwrap();
    }
    let record = store
        .commit_snapshot(
            &name,
            local_snapshot(markdown.as_bytes(), &document(&markdown)),
        )
        .unwrap();
    let receipt = ops::CaptureOutput::from(record).into_preview();
    assert_eq!(receipt.unit_count, 207);
    assert_eq!(receipt.units[1].heading_path, ["Mutex<T>", "clear_poison1"]);
    assert_eq!(receipt.units[1].alignment_key, "h:mutex<t>/clear_poison1#0");
    assert!(receipt.units.len() <= 50);
    assert_eq!(receipt.units_omitted, Some(207 - receipt.units.len()));
    assert!(serde_json::to_vec(&receipt).unwrap().len() < 25 * 1024);
    let last = CitationHandle {
        collection: name,
        snapshot_id: receipt.snapshot_id,
        locator: CitationLocator::Section(206),
        slice: None,
    };
    let read = ops::read_evidence_citation(
        state.path(),
        &last,
        super::ops::CitationOptions {
            max_bytes: None,
            verify_blob: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(read.content, &markdown[markdown.rfind("## ").unwrap()..]);
}

#[tokio::test]
async fn renamed_document_titles_and_renumbered_sections_align_in_document_order() {
    use super::diff::{diff_evidence, DiffDetails, DiffTarget};
    use std::fmt::Write;
    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 2);
    let save = |rfc, offset| {
        let mut markdown = format!("# RFC {rfc}\n\n");
        for index in (1..=12).rev() {
            writeln!(
                markdown,
                "## [{}.](/section) Caching {index}\n\nVersion {rfc}.\n",
                index + offset
            )
            .unwrap();
        }
        writeln!(markdown, "## Scope {rfc}\n\n### Details\n\nBody.").unwrap();
        let record = store
            .commit_snapshot(
                &name,
                local_snapshot(markdown.as_bytes(), &document(&markdown)),
            )
            .unwrap();
        format!("{name}/{}", record.snapshot_id).parse().unwrap()
    };
    let target = DiffTarget::Pair {
        left: save(7234, 0),
        right: save(9111, 2),
    };
    let output = diff_evidence(state.path(), None, target, false, Some(64))
        .await
        .unwrap();
    let DiffDetails::Snapshot {
        changed_units,
        added_units,
        removed_units,
        ..
    } = output.details
    else {
        panic!("expected snapshot diff")
    };
    assert_eq!(changed_units.len(), 12);
    for (index, unit) in changed_units.iter().enumerate() {
        assert_eq!(unit.right.locator, format!("sec:{}", index + 1));
    }
    assert!(!changed_units[0].line_diff.is_empty());
    for units in [added_units, removed_units] {
        assert_eq!(units.len(), 3);
        assert_eq!(units[0].locator, "sec:0");
        assert_eq!(units[2].heading, "Details");
    }
}

#[test]
fn snippet_snaps_partial_context_words_and_replays_exact_bytes() {
    let passage = "préambule, green needle silver afternoon winds";
    let first = passage.find("needle").unwrap();
    let (snippet, range) = search::select_snippet_window(passage, &[(first, first + 6, 0)], 27);
    assert_eq!(snippet, "needle silver");
    let (start, end) = range.unwrap();
    assert_eq!(&passage[start..end], snippet);
}

#[tokio::test]
async fn archived_link_heading_citations_survive_reextraction() {
    use super::diff::{diff_evidence, DiffDetails, DiffTarget};
    use crate::fetch::ProjectionUnitStart;
    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 1);
    let md = "# Guide\n\n## [Rules](https://example.com)\n\nStable text.";
    let mut archived = document(md);
    archived.units_hint = ProjectionUnitsHint::OpenApi {
        spans: vec![
            ProjectionUnitStart {
                byte_start: 0,
                heading: "Guide".into(),
                alignment_key: "h:guide#0".into(),
            },
            ProjectionUnitStart {
                byte_start: md.find("##").unwrap(),
                heading: "[Rules](https://example.com)".into(),
                alignment_key: "h:guide/[rules](https:%2f%2fexample.com)#0".into(),
            },
        ],
    };
    let record = store
        .commit_snapshot(&name, local_snapshot(md.as_bytes(), &archived))
        .unwrap();
    for suffix in ["", "@4..9"] {
        let cite = format!("cite:{name}/{}#sec:1{suffix}", record.snapshot_id);
        let result = diff_evidence(
            state.path(),
            None,
            DiffTarget::Pair {
                left: cite.parse().unwrap(),
                right: cite.parse().unwrap(),
            },
            true,
            None,
        )
        .await
        .unwrap();
        let DiffDetails::Passage {
            left_slice_sha256, ..
        } = result.details
        else {
            panic!()
        };
        let text = if suffix.is_empty() {
            &md[md.find("##").unwrap()..]
        } else {
            "Rules"
        };
        assert_eq!(left_slice_sha256, crate::fetch::sha256_hex(text.as_bytes()));
    }
}

#[tokio::test]
async fn secondary_alignment_respects_titles_hierarchy_and_duplicate_order() {
    use super::diff::{diff_evidence, DiffDetails, DiffTarget};
    for (a, b, ambiguous) in [
        ("# Alpha\n\n## Beta", "# Beta\n\n## Alpha", false),
        (
            "## Installation\n\n### Details",
            "## Security\n\n### Details",
            false,
        ),
        (
            "# Alpha\n\n## 2. Rules\n\n## 10. Rules",
            "# Beta\n\n## 3. Rules\n\n## 11. Rules",
            true,
        ),
    ] {
        let state = StateDirectory::new();
        let (store, name, _) = initialize(&state, 2);
        let save = |md: &str| {
            let record = store
                .commit_snapshot(&name, local_snapshot(md.as_bytes(), &document(md)))
                .unwrap();
            format!("{name}/{}", record.snapshot_id).parse().unwrap()
        };
        let out = diff_evidence(
            state.path(),
            None,
            DiffTarget::Pair {
                left: save(a),
                right: save(b),
            },
            false,
            None,
        )
        .await
        .unwrap();
        let DiffDetails::Snapshot {
            changed_units,
            unchanged_unit_count,
            added_units,
            removed_units,
            ambiguous_units,
        } = out.details
        else {
            panic!()
        };
        assert!(changed_units.is_empty() && unchanged_unit_count == 0);
        assert_eq!(ambiguous_units.len(), usize::from(ambiguous));
        if ambiguous {
            for side in [&ambiguous_units[0].left, &ambiguous_units[0].right] {
                assert_eq!(side[0].locator, "sec:1");
                assert_eq!(side[1].locator, "sec:2");
            }
        } else {
            assert_eq!((added_units.len(), removed_units.len()), (2, 2));
        }
    }
}

#[test]
fn receipt_budget_includes_escaped_metadata() {
    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 1);
    let md = format!("# {}", "α".repeat(24000));
    let record = store
        .commit_snapshot(&name, local_snapshot(md.as_bytes(), &document(&md)))
        .unwrap();
    let mut output = ops::CaptureOutput::from(record);
    output.provenance.title = Some(md.clone());
    output.provenance.warning = Some("\0".repeat(45000));
    let receipt = output.into_preview();
    assert!(serde_json::to_vec(&receipt).unwrap().len() + 1 < 40960);
    assert!(receipt.provenance.title.unwrap().ends_with("[omitted]"));
    assert_eq!(
        receipt.provenance.acquired_sha256,
        crate::fetch::sha256_hex(md.as_bytes())
    );
}

#[test]
fn citation_window_drops_partial_markdown_links() {
    let text = "[past](https://example.org/old) needle [future](https://example.org/next)";
    let first = text.find("needle").unwrap();
    let (excerpt, range) = search::select_snippet_window(text, &[(first, first + 6, 0)], 35);
    assert_eq!(excerpt, "needle");
    assert_eq!(range, Some((first, first + 6)));
}

#[test]
fn evidence_search_demotes_toc_units_and_dot_leader_snippets_with_exact_replay() {
    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 4);

    // 1. Single-unit RFC-like plain-text document with a dot-leader TOC before body sections.
    let rfc = concat!(
        "```\n",
        "Table of Contents\n\n",
        "   3. 428 Precondition Required .......................................2\n",
        "   4. 429 Too Many Requests ...........................................3\n",
        "   5. 431 Request Header Fields Too Large .............................4\n",
        "```\n\n",
        "* * *\n\n",
        "```\n",
        "4.  429 Too Many Requests\n\n",
        "   The 429 status code indicates that the user has sent too many\n",
        "   requests in a given amount of time (\"rate limiting\").\n",
        "   Responses MAY include a Retry-After header.\n",
        "```\n",
    );
    store
        .commit_snapshot(&name, local_snapshot(rfc.as_bytes(), &document(rfc)))
        .unwrap();

    for query in ["429", "429 Too Many Requests"] {
        let out =
            super::search::search_evidence_collection(state.path(), &name, query, 4, None).unwrap();
        assert_eq!(out.matches.len(), 1);
        let hit = &out.matches[0];
        assert!(
            hit.snippet.contains("The 429 status code indicates"),
            "query {query:?} landed on TOC instead of body: {:?}",
            hit.snippet
        );
        let handle = hit.snippet_citation.as_ref().unwrap().as_handle();
        let replay = super::ops::read_evidence_citation(
            state.path(),
            handle,
            super::ops::CitationOptions {
                max_bytes: None,
                verify_blob: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(replay.content, hit.snippet);
    }

    // 2. Multi-unit Markdown document with a short link-heavy Table of Contents unit.
    let state2 = StateDirectory::new();
    let (store2, name2, _) = initialize(&state2, 4);
    let md = concat!(
        "# Spec\n\n",
        "## Table of Contents\n\n",
        "- [1. Overview](#overview)\n",
        "- [2. Signature Base](#signature-base)\n",
        "- [3. Security](#security)\n\n",
        "## 1. Overview\n\n",
        "Background text about HTTP messages.\n\n",
        "## 2. Signature Base\n\n",
        "The signature base is constructed deterministically from covered components, ",
        "including every required parameter and ordered component line in the specification.\n",
    );
    store2
        .commit_snapshot(&name2, local_snapshot(md.as_bytes(), &document(md)))
        .unwrap();

    let out =
        super::search::search_evidence_collection(state2.path(), &name2, "Signature Base", 4, None)
            .unwrap();
    assert_eq!(out.matches.len(), 2);
    assert_eq!(out.matches[0].heading, "2. Signature Base");
    assert_eq!(out.matches[1].heading, "Table of Contents");
    assert!(out.matches[0].score > out.matches[1].score);
}

#[test]
fn crash_consistency_recovers_idempotently_across_every_publication_and_delete_stage() {
    fn write_private(path: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
    }

    let state = StateDirectory::new();
    let (store, name, col_dir) = initialize(&state, 8);
    let locks_dir = state.path().join("evidence/.locks");
    let proj1 = document("# Doc One\n\nCommitted first body.");
    let proj2 = document("# Doc Two\n\nCommitted second body sharing blob.");
    let proj3 = document("# Doc Three\n\nPost-recovery body.");
    let shared_raw = b"shared-raw-bytes-v1";
    let first = store
        .commit_snapshot(&name, local_snapshot(shared_raw, &proj1))
        .unwrap();
    let shared = store
        .commit_snapshot(&name, local_snapshot(shared_raw, &proj2))
        .unwrap();
    let first_citation = handle(&name, &first);
    let shared_citation = handle(&name, &shared);
    let expected_first_bytes = store.read_citation(&first_citation, true).unwrap();
    let expected_shared_bytes = store.read_citation(&shared_citation, true).unwrap();

    // Stage 1: interrupted sequence advance (sequence file ahead + leftover .tmp-*.sequence).
    let seq_path = locks_dir.join(format!("{name}.sequence"));
    let seq_tmp = locks_dir.join(format!(".tmp-{name}.sequence"));
    let old_seq = u64::from_be_bytes(fs::read(&seq_path).unwrap().try_into().unwrap());
    let bumped_seq = old_seq + 17;
    write_private(&seq_path, &bumped_seq.to_be_bytes());
    write_private(&seq_tmp, &999u64.to_be_bytes());

    // Stage 2: interrupted blob publish/sync (orphan blob + leftover blob .tmp-*).
    let orphan_blob = col_dir.join(format!("blobs/{}.blob", "a".repeat(64)));
    let orphan_blob_tmp = col_dir.join("blobs/.tmp-interrupted-blob");
    write_private(&orphan_blob, b"partial-blob-data");
    write_private(&orphan_blob_tmp, b"partial-blob-tmp");

    // Stage 3: interrupted snapshot publish/sync (projection-only, projection+record, and .tmp-*).
    let orphan_md_only = col_dir.join("snapshots/ev_1111111111111111.md");
    let orphan_pair_md = col_dir.join("snapshots/ev_2222222222222222.md");
    let orphan_pair_json = col_dir.join("snapshots/ev_2222222222222222.json");
    let orphan_snap_tmp = col_dir.join("snapshots/.tmp-interrupted-snap");
    write_private(&orphan_md_only, b"# Unreferenced projection");
    write_private(&orphan_pair_md, b"# Unreferenced pair");
    write_private(&orphan_pair_json, b"{truncated");
    write_private(&orphan_snap_tmp, b"partial-snap-tmp");

    // Stage 4: interrupted manifest replacement (leftover corrupt .tmp-manifest.json).
    let manifest_tmp = col_dir.join(".tmp-manifest.json");
    write_private(&manifest_tmp, b"{corrupt-partial-manifest");

    // Reopen read-only: committed snapshots remain byte-identical and intact.
    let reopened = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let list_before = reopened.list_snapshots(&name).unwrap();
    assert_eq!(list_before.snapshots.len(), 2);
    assert_eq!(
        reopened
            .read_citation(&first_citation, true)
            .unwrap()
            .passage(),
        expected_first_bytes.passage()
    );
    assert_eq!(
        reopened
            .read_citation(&shared_citation, true)
            .unwrap()
            .passage(),
        expected_shared_bytes.passage()
    );

    // No transaction intent proves ownership of these final names. Only a
    // local decision can remove them. Scratch files are safe to collect.
    assert!(reopened
        .commit_snapshot(&name, local_snapshot(b"unique-raw-v3", &proj3))
        .is_err());
    purge(&state, &name, &"a".repeat(64));
    purge(&state, &name, "ev_1111111111111111");
    purge(&state, &name, "ev_2222222222222222");
    let third = reopened
        .commit_snapshot(&name, local_snapshot(b"unique-raw-v3", &proj3))
        .unwrap();
    let new_seq = u64::from_be_bytes(fs::read(&seq_path).unwrap().try_into().unwrap());
    assert!(
        new_seq > bumped_seq,
        "sequence {new_seq} must strictly advance past interrupted high-water mark {bumped_seq}"
    );
    for stale in [
        &orphan_blob,
        &orphan_blob_tmp,
        &orphan_md_only,
        &orphan_pair_md,
        &orphan_pair_json,
        &orphan_snap_tmp,
        &manifest_tmp,
    ] {
        assert!(
            !stale.exists(),
            "recovery must collect orphan {}",
            stale.display()
        );
    }

    // Stage 5: interrupted post-manifest delete unlink.
    // (a) Remove `third` (unique blob) from manifest only, leaving .json, .md, and .blob behind.
    // (b) Also verify deleting `first` (shared blob) removes its snapshot files while preserving the shared blob.
    let manifest_path = col_dir.join("manifest.json");
    let mut after_third = reopened.list_snapshots(&name).unwrap();
    let third_entry = after_third
        .snapshots
        .remove(third.snapshot_id.as_str())
        .unwrap();
    after_third.total_bytes = after_third
        .total_bytes
        .saturating_sub(third_entry.bytes_on_disk)
        .saturating_sub(third.source_bytes);
    write_private(&manifest_path, &serde_json::to_vec(&after_third).unwrap());

    let third_json = col_dir.join(format!("snapshots/{}.json", third.snapshot_id));
    let third_md = col_dir.join(format!("snapshots/{}.md", third.snapshot_id));
    let third_blob = col_dir.join(format!("blobs/{}.blob", third.acquired_sha256));
    assert!(third_json.exists() && third_md.exists() && third_blob.exists());

    let reopened2 = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    assert_eq!(
        reopened2
            .read_citation(&handle(&name, &third), false)
            .unwrap_err()
            .kind(),
        "not_found"
    );
    assert_eq!(reopened2.list_snapshots(&name).unwrap().snapshots.len(), 2);

    assert!(reopened2
        .delete_snapshot(&name, &first.snapshot_id)
        .is_err());
    assert!(third_json.exists() && third_md.exists() && third_blob.exists());
    purge(&state, &name, third.snapshot_id.as_str());
    let post_delete = reopened2
        .delete_snapshot(&name, &first.snapshot_id)
        .unwrap();
    assert_eq!(post_delete.snapshots.len(), 1);
    assert!(!third_json.exists() && !third_md.exists() && !third_blob.exists());
    let shared_blob = col_dir.join(format!("blobs/{}.blob", shared.acquired_sha256));
    assert!(
        shared_blob.exists(),
        "shared blob still referenced by remaining snapshot must survive recovery"
    );
    assert_eq!(
        reopened2
            .read_citation(&shared_citation, true)
            .unwrap()
            .passage(),
        expected_shared_bytes.passage()
    );

    // Stage 6: interrupted retired collection deletion leaves residue that clears idempotently.
    let gone = CollectionName::parse("gone").unwrap();
    reopened2
        .init_collection(&gone, DEFAULT_MAX_TOTAL_BYTES, 4, McpAccess::None)
        .unwrap();
    let gone_dir = state.path().join("evidence/gone");
    let retired_name_dir = state.path().join("evidence/.tmp-delete-gone");
    let gone_record = reopened2
        .commit_snapshot(&gone, local_snapshot(b"gone", &proj3))
        .unwrap();
    fs::rename(&gone_dir, &retired_name_dir).unwrap();
    fs::remove_file(retired_name_dir.join(format!("snapshots/{}.json", gone_record.snapshot_id)))
        .unwrap();
    reopened2.delete_collection(&gone).unwrap();
    assert!(!retired_name_dir.exists());

    // Idempotency: repeated init + list + read converges to identical state and accounting.
    let converged_a = reopened2
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
        .unwrap();
    let converged_b = reopened2
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
        .unwrap();
    assert_eq!(converged_a.total_bytes, converged_b.total_bytes);
    assert_eq!(converged_a.snapshots.len(), 1);
    assert_eq!(converged_a.total_bytes, post_delete.total_bytes);
    // Stage-1 leftover `.tmp-<col>.sequence` is also cleaned automatically by `replace()`.
    assert!(!seq_tmp.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_directory_entry_fails_closed_during_orphan_scan() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let state = StateDirectory::new();
    let (store, name, _) = initialize(&state, 4);
    let md = "# Title\n\nBody text.\n";
    store
        .commit_snapshot(&name, local_snapshot(md.as_bytes(), &document(md)))
        .unwrap();
    let bad_name = OsStr::from_bytes(b"\xffbad");
    let bad_path = state
        .path()
        .join("evidence")
        .join(name.as_str())
        .join("snapshots")
        .join(bad_name);
    fs::write(&bad_path, b"x").unwrap();

    let err = store
        .commit_snapshot(
            &name,
            local_snapshot(b"# Second\n\nMore.\n", &document("# Second\n\nMore.\n")),
        )
        .unwrap_err();
    assert!(
        matches!(err, EvidenceError::IntegrityMismatch(ref msg) if msg.contains("non-UTF-8")),
        "expected non-UTF-8 integrity error, got {err:?}"
    );
    let _ = fs::remove_file(&bad_path);
}

#[test]
fn unified_membership_walk_covers_shared_blob_conflict_budget_multi_issue_and_sorted_orphans() {
    use super::ops::verify_evidence;
    use crate::fetch::sha256_hex;

    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 4);
    let raw = b"shared-source-bytes";
    let first = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# Doc\n\nOne")))
        .unwrap();
    let second = store
        .commit_snapshot(&name, local_snapshot(raw, &document("# Doc\n\nTwo")))
        .unwrap();
    let third = store
        .commit_snapshot(
            &name,
            local_snapshot(b"distinct-blob", &document("# Doc\n\nThree")),
        )
        .unwrap();

    let manifest_path = path.join("manifest.json");
    let orig_manifest_bytes = fs::read(&manifest_path).unwrap();
    let orig_manifest: CollectionManifest = serde_json::from_slice(&orig_manifest_bytes).unwrap();
    let third_record_path = path.join(format!("snapshots/{}.json", third.snapshot_id));
    let orig_third_record = fs::read(&third_record_path).unwrap();
    let third_blob_path = path.join(format!("blobs/{}.blob", third.acquired_sha256));
    let orig_third_blob = fs::read(&third_blob_path).unwrap();

    let orphans = [
        path.join(format!("blobs/{}.blob", "0".repeat(64))),
        path.join(".tmp-z-root"),
        path.join("snapshots/.tmp-a-snap"),
    ];
    for entry in &orphans {
        orphan(entry);
    }

    // 1. Healthy collection with orphans reports deterministic sorted orphan paths.
    let report = verify_evidence(state.path(), Some(&name)).unwrap();
    assert!(report.ok);
    assert_eq!(report.snapshots_verified, 3);
    assert_eq!(report.blobs_verified, 2);
    assert_eq!(
        report.collections[0].orphan_files,
        vec![
            ".tmp-z-root".to_owned(),
            format!("blobs/{}.blob", "0".repeat(64)),
            "snapshots/.tmp-a-snap".to_owned(),
        ]
    );

    // 2. Shared-blob size conflict fails both diagnostic verify and strict recovery before unlink.
    let (earlier, later) = if first.snapshot_id < second.snapshot_id {
        (&first, &second)
    } else {
        (&second, &first)
    };
    let later_record_path = path.join(format!("snapshots/{}.json", later.snapshot_id));
    let orig_later_record = fs::read(&later_record_path).unwrap();
    let mut conflicting: SnapshotRecord = serde_json::from_slice(&orig_later_record).unwrap();
    conflicting.source_bytes += 1;
    let conflicting_bytes = serde_json::to_vec(&conflicting).unwrap();
    let mut conflict_manifest = orig_manifest.clone();
    let later_entry = conflict_manifest
        .snapshots
        .get_mut(later.snapshot_id.as_str())
        .unwrap();
    let old_bytes = later_entry.bytes_on_disk;
    let new_bytes = old_bytes - orig_later_record.len() as u64 + conflicting_bytes.len() as u64;
    later_entry.record_sha256 = sha256_hex(&conflicting_bytes);
    later_entry.bytes_on_disk = new_bytes;
    conflict_manifest.total_bytes = conflict_manifest.total_bytes - old_bytes + new_bytes;
    fs::write(&later_record_path, &conflicting_bytes).unwrap();
    fs::write(
        &manifest_path,
        serde_json::to_vec(&conflict_manifest).unwrap(),
    )
    .unwrap();

    let conflict_report = verify_evidence(state.path(), Some(&name)).unwrap();
    assert!(!conflict_report.ok);
    assert_eq!(conflict_report.collections[0].issues.len(), 1);
    assert_eq!(
        conflict_report.collections[0].issues[0]
            .snapshot_id
            .as_deref(),
        Some(later.snapshot_id.as_str())
    );
    assert!(conflict_report.collections[0].issues[0]
        .detail
        .contains("blob size conflict"));
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(b"new", &document("# New\n\nBody")))
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );
    assert!(orphans.iter().all(|entry| entry.exists()));

    // 3. Multiple simultaneous issues accumulate in diagnostic mode while strict mode preserves orphans.
    fs::write(&later_record_path, &orig_later_record).unwrap();
    fs::write(&manifest_path, &orig_manifest_bytes).unwrap();
    fs::write(&third_record_path, b"{corrupt").unwrap();
    let shared_blob_path = path.join(format!("blobs/{}.blob", earlier.acquired_sha256));
    let orig_shared_blob = fs::read(&shared_blob_path).unwrap();
    fs::write(&shared_blob_path, b"tampered-shared-blob").unwrap();

    let multi = verify_evidence(state.path(), Some(&name)).unwrap();
    assert!(!multi.ok);
    assert_eq!(multi.collections[0].issues.len(), 3);
    assert_eq!(multi.collections[0].orphan_files.len(), 3);
    assert_eq!(
        store
            .delete_snapshot(&name, &earlier.snapshot_id)
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );
    assert!(orphans.iter().all(|entry| entry.exists()));

    // 4. Verified bytes exceeding collection budget fail both diagnostic verify and strict recovery.
    fs::write(&shared_blob_path, &orig_shared_blob).unwrap();
    fs::write(&third_record_path, &orig_third_record).unwrap();
    fs::write(&third_blob_path, &orig_third_blob).unwrap();
    let mut over_budget = orig_manifest.clone();
    over_budget.max_total_bytes = orig_manifest.total_bytes - 1;
    fs::write(&manifest_path, serde_json::to_vec(&over_budget).unwrap()).unwrap();

    let budget_report = verify_evidence(state.path(), Some(&name)).unwrap();
    assert!(!budget_report.ok);
    assert!(budget_report.collections[0]
        .issues
        .iter()
        .any(|issue| issue.snapshot_id.is_none()
            && issue.detail.contains("exceed collection budget")));
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(b"new", &document("# New\n\nBody")))
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );
    assert!(orphans.iter().all(|entry| entry.exists()));

    // 5. Stale totals do not authorize deleting unlisted files during repair.
    let orig_total_bytes = orig_manifest.total_bytes;
    let mut stale = orig_manifest;
    stale.total_bytes = 0;
    fs::write(&manifest_path, serde_json::to_vec(&stale).unwrap()).unwrap();
    let stale_report = verify_evidence(state.path(), Some(&name)).unwrap();
    assert!(!stale_report.ok);
    assert!(stale_report.collections[0].issues[0]
        .detail
        .contains("does not match verified bytes"));
    assert!(store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 4, McpAccess::None)
        .is_err());
    purge(&state, &name, &"0".repeat(64));
    let repaired = store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 4, McpAccess::None)
        .unwrap();
    assert_eq!(repaired.total_bytes, orig_total_bytes);
    assert!(orphans.iter().all(|entry| !entry.exists()));
    assert!(verify_evidence(state.path(), Some(&name)).unwrap().ok);
}

#[test]
fn empty_collection_verifies_cleanly_without_orphans() {
    let state = StateDirectory::new();
    let (_, name, _) = initialize(&state, 2);
    let report = super::ops::verify_evidence(state.path(), Some(&name)).unwrap();
    assert!(report.ok);
    assert_eq!(report.snapshots_verified, 0);
    assert_eq!(report.blobs_verified, 0);
    assert!(report.collections[0].orphan_files.is_empty());
    assert!(report.collections[0].issues.is_empty());
}

#[test]
fn stale_manifest_accounting_and_size_drift_reject_commit_without_orphans() {
    let state = StateDirectory::new();
    let store = EvidenceStore::new(state.path()).unwrap();
    let name = CollectionName::parse("budget_guard").unwrap();
    // Choose a collection budget so the initial snapshot occupies ~85% with room
    // for a small deduplicated shared-blob commit, but not a ~20% new-blob commit.
    let raw = vec![b'r'; 10_000];
    let first_doc = document("# First\n\nPrimary body.");
    store
        .init_collection(&name, DEFAULT_MAX_TOTAL_BYTES, 8, McpAccess::None)
        .unwrap();
    let first = store
        .commit_snapshot(&name, local_snapshot(&raw, &first_doc))
        .unwrap();
    let path = state.path().join("evidence/budget_guard");
    let manifest_path = path.join("manifest.json");
    let sequence_path = state.path().join("evidence/.locks/budget_guard.sequence");
    let mut manifest: CollectionManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let first_total = manifest.total_bytes;
    let tight_budget = first_total + (first_total / 5);
    manifest.max_total_bytes = tight_budget;
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    // Shared source blob whose metadata fits inside the remaining ~17% headroom
    // admits cleanly and counts the shared blob bytes exactly once.
    let shared_doc = document("# Second\n\nShared source.");
    let second = store
        .commit_snapshot(&name, local_snapshot(&raw, &shared_doc))
        .unwrap();
    let after_shared: CollectionManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(
        after_shared.total_bytes,
        raw.len() as u64
            + after_shared
                .snapshots
                .values()
                .map(|entry| entry.bytes_on_disk)
                .sum::<u64>()
    );
    assert_eq!(fs::read_dir(path.join("blobs")).unwrap().count(), 1);

    // Top up with a second shared-source snapshot or tune max_total_bytes so the
    // orphan-free collection sits at ~90% of budget.
    let mut near_full = after_shared.clone();
    near_full.max_total_bytes = near_full.total_bytes * 10 / 9;
    let oversized_raw = vec![b'z'; (near_full.max_total_bytes / 5) as usize];
    let oversized_doc = document("# Too Large\n\nExceeds remaining headroom.");
    let exact_bytes = near_full.total_bytes;

    // 1. Stale manifest total_bytes = 0 (no orphans) rejects commit before writing.
    let mut stale = near_full.clone();
    stale.total_bytes = 0;
    let stale_bytes = serde_json::to_vec(&stale).unwrap();
    fs::write(&manifest_path, &stale_bytes).unwrap();
    let prior_sequence = fs::read(&sequence_path).unwrap();
    let err = store
        .commit_snapshot(&name, local_snapshot(&oversized_raw, &oversized_doc))
        .unwrap_err();
    assert_eq!(err.kind(), "integrity_mismatch");
    assert_eq!(fs::read(&manifest_path).unwrap(), stale_bytes);
    assert_eq!(fs::read(&sequence_path).unwrap(), prior_sequence);
    assert_eq!(fs::read_dir(path.join("blobs")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(path.join("snapshots")).unwrap().count(), 4);

    // 2. Same stale total_bytes = 0 with an orphan file also rejects commit consistently.
    let orphan_path = path.join(".tmp-orphan");
    orphan(&orphan_path);
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(&oversized_raw, &oversized_doc))
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );
    assert!(orphan_path.exists());
    fs::remove_file(&orphan_path).unwrap();

    // 3. Deflated entry bytes_on_disk paired with matching deflated total_bytes is rejected.
    let mut deflated = near_full.clone();
    let first_entry = deflated
        .snapshots
        .get_mut(first.snapshot_id.as_str())
        .unwrap();
    first_entry.bytes_on_disk = first_entry.bytes_on_disk.saturating_sub(1);
    deflated.total_bytes = deflated.total_bytes.saturating_sub(1);
    fs::write(&manifest_path, serde_json::to_vec(&deflated).unwrap()).unwrap();
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(&oversized_raw, &oversized_doc))
            .unwrap_err()
            .kind(),
        "integrity_mismatch"
    );

    // 4. Restore valid entry.bytes_on_disk with stale manifest total_bytes = 0, then
    //    repair via init_collection. Verified bytes match exact_bytes, and budget
    //    enforcement rejects the ~20% new-blob commit with budget_exceeded while
    //    keeping shared reads intact.
    fs::write(&manifest_path, &stale_bytes).unwrap();
    let repaired = store
        .init_collection(&name, near_full.max_total_bytes, 8, McpAccess::None)
        .unwrap();
    assert_eq!(repaired.total_bytes, exact_bytes);
    assert_eq!(
        store
            .commit_snapshot(&name, local_snapshot(&oversized_raw, &oversized_doc))
            .unwrap_err()
            .kind(),
        "budget_exceeded"
    );
    assert_eq!(
        store
            .read_citation(&handle(&name, &second), true)
            .unwrap()
            .passage(),
        shared_doc.document.content
    );
}

#[test]
fn verified_record_loading_and_offline_verify_check_optional_manifest_summaries() {
    use super::ops::verify_evidence;

    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 4);
    let long_utf8_title = "é".repeat(140);
    let mut titled_doc = document("# Long Title\n\nSection body.");
    titled_doc.document.title = Some(long_utf8_title.clone());
    let untitled_doc = document("# Untitled\n\nNo document title.");
    let titled = store
        .commit_snapshot(&name, local_snapshot(b"titled-source", &titled_doc))
        .unwrap();
    let untitled = store
        .commit_snapshot(&name, local_snapshot(b"untitled-source", &untitled_doc))
        .unwrap();

    let manifest_path = path.join("manifest.json");
    let orig_manifest: CollectionManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(
        orig_manifest.snapshots[titled.snapshot_id.as_str()]
            .title
            .as_deref(),
        Some(super::store::summary_title(&long_utf8_title).as_str())
    );
    assert!(orig_manifest.snapshots[untitled.snapshot_id.as_str()]
        .title
        .is_none());
    assert!(verify_evidence(state.path(), Some(&name)).unwrap().ok);

    let assert_tamper_rejected =
        |label: &str, snap: &SnapshotRecord, manifest: &CollectionManifest| {
            fs::write(&manifest_path, serde_json::to_vec(manifest).unwrap()).unwrap();
            let report = verify_evidence(state.path(), Some(&name)).unwrap();
            assert!(
                !report.ok,
                "{label}: verify_evidence should reject tampering"
            );
            assert_eq!(
                report.collections[0].issues[0].snapshot_id.as_deref(),
                Some(snap.snapshot_id.as_str()),
                "{label}"
            );
            assert_eq!(
                report.collections[0].issues[0].kind, "integrity_mismatch",
                "{label}"
            );
            assert_eq!(
                store
                    .read_citation(&handle(&name, snap), false)
                    .unwrap_err()
                    .kind(),
                "integrity_mismatch",
                "{label}"
            );
        };

    // Tampered manifest title on both titled and untitled snapshots.
    let mut bad_title = orig_manifest.clone();
    bad_title
        .snapshots
        .get_mut(titled.snapshot_id.as_str())
        .unwrap()
        .title = Some("Forged Title".into());
    assert_tamper_rejected("tampered title", &titled, &bad_title);

    let mut injected_title = orig_manifest.clone();
    injected_title
        .snapshots
        .get_mut(untitled.snapshot_id.as_str())
        .unwrap()
        .title = Some("Injected Title".into());
    assert_tamper_rejected(
        "injected title on untitled record",
        &untitled,
        &injected_title,
    );

    // Tampered manifest unit_count.
    let mut bad_units = orig_manifest.clone();
    bad_units
        .snapshots
        .get_mut(titled.snapshot_id.as_str())
        .unwrap()
        .unit_count = Some(titled.units.len() + 1);
    assert_tamper_rejected("tampered unit_count", &titled, &bad_units);

    // Tampered manifest origin_kind.
    let mut bad_origin = orig_manifest.clone();
    bad_origin
        .snapshots
        .get_mut(titled.snapshot_id.as_str())
        .unwrap()
        .origin_kind = Some(OriginKind::PublicHttp);
    assert_tamper_rejected("tampered origin_kind", &titled, &bad_origin);

    // Tampered manifest capture_seq (changed or stripped on a modern snapshot).
    let mut bad_seq = orig_manifest.clone();
    bad_seq
        .snapshots
        .get_mut(titled.snapshot_id.as_str())
        .unwrap()
        .capture_seq = Some(titled.capture_seq.unwrap() + 10);
    assert_tamper_rejected("tampered capture_seq", &titled, &bad_seq);

    let mut stripped_seq = orig_manifest.clone();
    stripped_seq
        .snapshots
        .get_mut(titled.snapshot_id.as_str())
        .unwrap()
        .capture_seq = None;
    assert_tamper_rejected("stripped capture_seq", &titled, &stripped_seq);

    // Legacy manifest entries omitting optional title / unit_count / origin_kind remain valid.
    let mut legacy = orig_manifest;
    for entry in legacy.snapshots.values_mut() {
        entry.title = None;
        entry.unit_count = None;
        entry.origin_kind = None;
    }
    fs::write(&manifest_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(verify_evidence(state.path(), Some(&name)).unwrap().ok);
    assert!(store.read_citation(&handle(&name, &titled), true).is_ok());
    assert!(store.read_citation(&handle(&name, &untitled), true).is_ok());
}

#[tokio::test]
async fn latest_for_url_orders_same_second_captures_by_capture_seq_with_legacy_fallback() {
    use super::diff::{diff_evidence, DiffTarget};
    use super::ops::verify_evidence;
    use crate::fetch::sha256_hex;

    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 8);
    let url = "https://example.com/changelog";
    let save = |body: &str| {
        let proj = document(&format!("# Changelog\n\n{body}"));
        let snap = CommitSnapshot {
            final_url: Some(url),
            ..local_snapshot(body.as_bytes(), &proj)
        };
        store.commit_snapshot(&name, snap).unwrap()
    };

    // 1. Live commits receive strictly increasing capture_seq even across deletions.
    let s1 = save("Version 1");
    let s2 = save("Version 2");
    let s3 = save("Version 3");
    assert_eq!(s1.capture_seq, Some(1));
    assert_eq!(s2.capture_seq, Some(2));
    assert_eq!(s3.capture_seq, Some(3));
    store.delete_snapshot(&name, &s3.snapshot_id).unwrap();
    let s4 = save("Version 4");
    assert!(s4.capture_seq.unwrap() > s3.capture_seq.unwrap());
    let live_manifest = store.list_snapshots(&name).unwrap();
    assert_eq!(
        live_manifest.snapshots[s1.snapshot_id.as_str()].capture_seq,
        s1.capture_seq
    );
    assert_eq!(
        live_manifest.snapshots[s4.snapshot_id.as_str()].capture_seq,
        s4.capture_seq
    );

    // 2. Choose a shared time at which real legacy IDs sort inversely
    // to their capture sequences. The last two must still win by sequence.
    let manifest_path = path.join("manifest.json");
    let old_manifest: CollectionManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let mut new_manifest = old_manifest.clone();
    new_manifest.snapshots.clear();
    let mut new_total = 0u64;
    let mut seen_blobs = std::collections::HashSet::new();
    let mut records = [s1, s2, s4];
    for rec in &mut records {
        rec.schema_version = 1;
        rec.extractor_version = "pleb-extract-e8".into();
        rec.structure = None;
    }
    let (ts, [first, second, last]) = (1_700_000_000u64..1_700_001_000)
        .find_map(|time| {
            let ids = std::array::from_fn::<_, 3, _>(|i| {
                records[i].captured_at_unix = time;
                let mut identity = super::store::snapshot_provenance(&records[i]).unwrap();
                identity.extend_from_slice(&[1u64, 2, 50][i].to_be_bytes());
                SnapshotId::derive(&identity)
            });
            (ids[0].as_str() > ids[1].as_str() && ids[1].as_str() > ids[2].as_str())
                .then_some((time, ids))
        })
        .unwrap();
    for ((mut rec, new_id), seq) in
        records
            .into_iter()
            .zip([&first, &second, &last])
            .zip([Some(1), Some(2), Some(50)])
    {
        let id_str = new_id.as_str();
        let old_id = rec.snapshot_id.clone();
        let old_md = fs::read(path.join(format!("snapshots/{old_id}.md"))).unwrap();
        fs::remove_file(path.join(format!("snapshots/{old_id}.json"))).unwrap();
        fs::remove_file(path.join(format!("snapshots/{old_id}.md"))).unwrap();

        rec.snapshot_id = new_id.clone();
        rec.captured_at_unix = ts;
        rec.capture_seq = seq;
        let encoded = serde_json::to_vec(&rec).unwrap();
        let write_private = |file_path: PathBuf, bytes: &[u8]| {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(file_path)
                .unwrap();
            file.write_all(bytes).unwrap();
        };
        write_private(path.join(format!("snapshots/{new_id}.json")), &encoded);
        write_private(path.join(format!("snapshots/{new_id}.md")), &old_md);
        let bytes_on_disk = encoded.len() as u64 + rec.projected_bytes;
        new_total += bytes_on_disk;
        if seen_blobs.insert(rec.acquired_sha256.clone()) {
            new_total += rec.source_bytes;
        }
        new_manifest.snapshots.insert(
            id_str.into(),
            ManifestSnapshotEntry {
                structure_sha256: None,
                acquired_sha256: rec.acquired_sha256,
                record_sha256: sha256_hex(&encoded),
                projected_sha256: rec.projected_sha256,
                bytes_on_disk,
                captured_at_unix: ts,
                final_url: rec.final_url,
                title: rec.title.as_deref().map(super::store::summary_title),
                unit_count: Some(rec.units.len()),
                origin_kind: Some(rec.origin_kind),
                capture_seq: seq,
                extensions: Default::default(),
            },
        );
    }
    new_manifest.total_bytes = new_total;
    fs::write(&manifest_path, serde_json::to_vec(&new_manifest).unwrap()).unwrap();
    assert!(verify_evidence(state.path(), Some(&name)).unwrap().ok);

    let diff = diff_evidence(
        state.path(),
        None,
        DiffTarget::LatestForUrl {
            collection: name.clone(),
            url: url.into(),
        },
        false,
        None,
    )
    .await
    .unwrap();
    assert_eq!(diff.left_citation, format!("cite:audit/{second}#doc"));
    assert_eq!(diff.right_citation, format!("cite:audit/{last}#doc"));

    // 3. Legacy snapshots (capture_seq: None) with identical timestamps fall back
    //    deterministically to snapshot_id, while sequenced captures sort after them.
    let set_seq = |manifest: &mut CollectionManifest, id_str: &str, seq: Option<u64>| {
        let rec_path = path.join(format!("snapshots/{id_str}.json"));
        let mut rec: SnapshotRecord =
            serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
        rec.capture_seq = seq;
        let encoded = serde_json::to_vec(&rec).unwrap();
        fs::write(&rec_path, &encoded).unwrap();
        let entry = manifest.snapshots.get_mut(id_str).unwrap();
        let old_bytes = entry.bytes_on_disk;
        let new_bytes = encoded.len() as u64 + rec.projected_bytes;
        entry.record_sha256 = sha256_hex(&encoded);
        entry.bytes_on_disk = new_bytes;
        entry.capture_seq = seq;
        manifest.total_bytes = manifest.total_bytes - old_bytes + new_bytes;
    };
    let mut legacy_manifest = new_manifest;
    set_seq(&mut legacy_manifest, first.as_str(), None);
    set_seq(&mut legacy_manifest, second.as_str(), None);
    set_seq(&mut legacy_manifest, last.as_str(), None);
    fs::write(
        &manifest_path,
        serde_json::to_vec(&legacy_manifest).unwrap(),
    )
    .unwrap();
    assert!(verify_evidence(state.path(), Some(&name)).unwrap().ok);
    let legacy_diff = diff_evidence(
        state.path(),
        None,
        DiffTarget::LatestForUrl {
            collection: name.clone(),
            url: url.into(),
        },
        false,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        legacy_diff.left_citation,
        format!("cite:audit/{second}#doc")
    );
    assert_eq!(
        legacy_diff.right_citation,
        format!("cite:audit/{first}#doc")
    );

    // A sequenced capture (even with the lowest snapshot_id) ranks after legacy ties,
    // and new commits advance past max(existing capture_seq) even when .sequence lags.
    set_seq(&mut legacy_manifest, last.as_str(), Some(50));
    fs::write(
        &manifest_path,
        serde_json::to_vec(&legacy_manifest).unwrap(),
    )
    .unwrap();
    let seq_path = state.path().join("evidence/.locks/audit.sequence");
    fs::write(&seq_path, 1u64.to_be_bytes()).unwrap();
    assert!(verify_evidence(state.path(), Some(&name)).unwrap().ok);
    let mixed_diff = diff_evidence(
        state.path(),
        None,
        DiffTarget::LatestForUrl {
            collection: name.clone(),
            url: url.into(),
        },
        false,
        None,
    )
    .await
    .unwrap();
    assert_eq!(mixed_diff.left_citation, format!("cite:audit/{first}#doc"));
    assert_eq!(mixed_diff.right_citation, format!("cite:audit/{last}#doc"));

    let s5 = save("Version 5");
    assert_eq!(s5.capture_seq, Some(51));
}
