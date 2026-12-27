use super::*;
use crate::evidence::ops::{list_evidence, verify_evidence};
use crate::fetch::sha256_hex;
use serde_json::{json, Value};

const CAP: usize = 4 * 1024 * 1024;

fn replace_record(path: &Path, id: &SnapshotId, bytes: &[u8], cached: bool) {
    let manifest_path = path.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let record_path = path.join(format!("snapshots/{id}.json"));
    let previous = fs::metadata(&record_path).unwrap().len();
    let new_len = bytes.len() as u64;
    let entry = &mut manifest["snapshots"][id.as_str()];
    entry["record_sha256"] = json!(sha256_hex(bytes));
    entry["bytes_on_disk"] = json!(entry["bytes_on_disk"].as_u64().unwrap() - previous + new_len);
    if !cached {
        entry.as_object_mut().unwrap().remove("unit_count");
    }
    manifest["total_bytes"] = json!(manifest["total_bytes"].as_u64().unwrap() - previous + new_len);
    fs::write(record_path, bytes).unwrap();
    fs::write(manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

#[test]
fn oversized_future_record_has_one_verified_version_even_after_large_extensions() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 8);
    let valid = store
        .commit_snapshot(&name, local_snapshot(b"valid", &document("# Valid")))
        .unwrap();
    let other = store
        .commit_snapshot(&name, local_snapshot(b"other", &document("# Other")))
        .unwrap();
    let id = &other.snapshot_id;
    let mut record = serde_json::to_value(&other).unwrap();
    record["schema_version"] = json!(99);
    // Order the extension before the actual version, including a quoted decoy
    // and a nested schema. Exercise an escape across a reader boundary.
    record["a_extension"] = json!({"schema_version": 1, "note": "\"schema_version\": 1",
        "payload": ""});
    let empty = serde_json::to_string(&record).unwrap();
    let start = empty.find("\"payload\":\"").unwrap() + "\"payload\":\"".len();
    let boundary = CAP + 8192;
    record["a_extension"]["payload"] = json!(format!("{}\"}}[", "x".repeat(boundary - 1 - start)));
    let bytes = serde_json::to_vec(&record).unwrap();
    assert_eq!(&bytes[boundary - 1..boundary + 1], b"\\\"");
    assert!(memchr::memmem::find(&bytes[CAP..], br#""schema_version":99"#).is_some());
    let record_path = path.join(format!("snapshots/{id}.json"));
    for cached in [true, false] {
        replace_record(&path, id, &bytes, cached);
        let manifest = fs::read(path.join("manifest.json")).unwrap();
        let unsupported = |error: EvidenceError| {
            assert!(
                matches!(
                    error,
                    EvidenceError::UnsupportedSchemaVersion {
                        found: 99,
                        supported: 2,
                        ..
                    }
                ),
                "{error}"
            );
        };
        unsupported(list_evidence(state.path(), Some(&name)).unwrap_err());
        unsupported(
            store
                .read_citation(&handle(&name, &other), false)
                .unwrap_err(),
        );
        unsupported(store.delete_snapshot(&name, id).unwrap_err());
        let verification = verify_evidence(state.path(), Some(&name)).unwrap();
        assert!(!verification.ok);
        assert_eq!(verification.collections[0].issues.len(), 1);
        assert_eq!(
            verification.collections[0].issues[0].kind,
            "unsupported_schema_version"
        );
        assert_eq!(
            store
                .read_citation(&handle(&name, &valid), true)
                .unwrap()
                .passage(),
            "# Valid"
        );
        assert_eq!(fs::read(path.join("manifest.json")).unwrap(), manifest);
        assert_eq!(fs::read(&record_path).unwrap(), bytes);
    }
}

#[test]
fn oversized_current_record_and_unverified_version_are_not_future_versions() {
    let state = StateDirectory::new();
    let (store, name, path) = initialize(&state, 2);
    let record = store
        .commit_snapshot(&name, local_snapshot(b"source", &document("# Read")))
        .unwrap();
    let id = &record.snapshot_id;
    let mut large = serde_json::to_value(&record).unwrap();
    large["unknown"] = Value::String("a".repeat(CAP));
    replace_record(&path, id, &serde_json::to_vec(&large).unwrap(), true);
    let rejected = || {
        let error = store
            .read_citation(&handle(&name, &record), false)
            .unwrap_err();
        assert_eq!(error.kind(), "integrity_mismatch");
        // The existing cached summary survives corrupted data.
        assert!(list_evidence(state.path(), Some(&name)).is_ok());
    };
    rejected();
    // Same file length, schema changed without a matching manifest digest.
    large["schema_version"] = json!(9);
    fs::write(
        path.join(format!("snapshots/{id}.json")),
        serde_json::to_vec(&large).unwrap(),
    )
    .unwrap();
    rejected();
    // An authoritative digest for these exact bytes changes the classification.
    replace_record(&path, id, &serde_json::to_vec(&large).unwrap(), true);
    assert_eq!(
        list_evidence(state.path(), Some(&name)).unwrap_err().kind(),
        "unsupported_schema_version"
    );
    // A correct hash cannot make a malformed envelope authoritative.
    let mut malformed = serde_json::to_vec(&large).unwrap();
    malformed.push(b'}');
    replace_record(&path, id, &malformed, true);
    rejected();
    large["schema_version"] = Value::Null;
    replace_record(&path, id, &serde_json::to_vec(&large).unwrap(), true);
    rejected();

    // A structured record cannot claim the pre-cap exception by dropping
    // its outer marker. A malformed snapshot_id would trigger a serde error
    // if the reader reached full deserialization.
    large["schema_version"] = json!(1);
    large["snapshot_id"] = json!(false);
    replace_record(&path, id, &serde_json::to_vec(&large).unwrap(), true);
    let manifest = path.join("manifest.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    value["snapshots"][id.as_str()]
        .as_object_mut()
        .unwrap()
        .remove("structure_sha256");
    fs::write(manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    let error = store
        .read_citation(&handle(&name, &record), false)
        .unwrap_err();
    assert!(
        matches!(error, EvidenceError::IntegrityMismatch(reason) if reason == format!("{id}.json"))
    );
}
