mod common;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, Once};

use common::{
    build_minimal_text_pdf, build_outlined_text_pdf, http_response, mcp_tool_call,
    test_runtime_config, McpTestClient, MockHttpResponse, MockHttpServer, PlebCmd, TempStateDir,
};
use pleb::auth::{init_web_bot_auth, CredentialStorage};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::evidence::ops::capture_public_snapshot;
use pleb::evidence::{
    CanonicalExtractOptions, CollectionName, CommitSnapshot, EvidenceStore, McpAccess, OriginKind,
};
use pleb::fetch::{
    fetch_document, project_representation_offline, sha256_hex, FetchOptions, ProjectionRecipe,
    ProjectionUnitStart, ProjectionUnitsHint,
};
use pleb::policy::{page_cache::page_cache_stats, RenderMode};
use serde_json::{json, Value};
use tokio::sync::oneshot;

const BINARY: &str = env!("CARGO_BIN_EXE_pleb");
const SHELL: &[u8] = include_bytes!("corpus/ratchet_js_shell.html");
const HTML: &str = "<!doctype html><html><head><title>System Guide</title></head><body><main><h1>System Guide</h1><h2>Architecture</h2><p>The durable projection records café latency and verification details.</p><h2>Operations</h2><p>The runbook explains safe restarts and rollback for the service.</p></main></body></html>";
const OPEN_API: &[u8] = br#"{"openapi":"3.0.3","info":{"title":"Pets","version":"1"},"paths":{"/pets":{"get":{"summary":"List pets","responses":{}}}}}"#;

fn assert_refusal(actual: String, expected: &str) {
    let (reason, hint) = actual.split_once("; hint: ").unwrap_or((&actual, ""));
    assert_eq!(reason, expected);
    if expected.contains("(set_cookie)")
        || expected.contains("(no_store)")
        || expected.contains("(unsupported_vary)")
    {
        if expected.contains("(set_cookie)") && !hint.contains("<url>") {
            assert!(
                hint.contains("pleb fetch --raw 'http")
                    && hint.contains("' | pleb evidence import ")
            );
        } else {
            assert!(hint.contains("pleb fetch --raw <url> | pleb evidence import"));
        }
        assert!(hint.contains("only if safe for MCP readers"));
    } else {
        assert!(hint.is_empty());
    }
}

fn configure_environment() {
    static SET: Once = Once::new();
    SET.call_once(|| {
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    });
}

fn plain_command(state: &Path) -> Command {
    PlebCmd::new(state).with_state_dir_flag().into_std()
}

fn command(state: &Path) -> Command {
    let mut command = plain_command(state);
    command.arg("--json");
    command
}

fn evidence(state: &Path, args: &[&str]) -> Output {
    command(state).arg("evidence").args(args).output().unwrap()
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error(output: Output, code: i32, kind: &str) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["kind"], kind, "{error}");
    assert_eq!(error["exit_code"], code);
    error
}

fn import_file(state: &Path, collection: &str, path: &Path, flags: &[&str]) -> Output {
    command(state)
        .args(["evidence", "import", collection])
        .arg(path)
        .args(flags)
        .output()
        .unwrap()
}

fn write_input(state: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = state.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

fn string<'value>(value: &'value Value, field: &str) -> &'value str {
    value[field].as_str().unwrap()
}

fn files(root: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    fn collect(root: &Path, at: &Path, result: &mut BTreeMap<std::path::PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                collect(root, &path, result);
            } else {
                result.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    collect(root, root, &mut result);
    result
}

#[test]
fn read_only_operations_leave_missing_state_untouched() {
    let parent = TempStateDir::new();
    let missing = parent.path().join("missing");
    let reference = "audit/ev_0123456789abcdef";
    let citation = format!("cite:{reference}#doc");
    for state in [&missing, &parent.path().to_path_buf()] {
        assert_eq!(
            success(evidence(state, &["list"])),
            json!({"collections": []})
        );
        for args in [
            vec!["list", "audit"],
            vec!["read", &citation],
            vec!["search", "audit", "evidence"],
            vec!["diff", reference, reference],
        ] {
            error(evidence(state, &args), 1, "not_found");
        }
        assert!(!state.join("evidence").exists());
    }
    assert!(!missing.exists());
    let evidence_root = parent.path().join("evidence");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&evidence_root)
        .unwrap();
    assert_eq!(
        success(evidence(parent.path(), &["list"])),
        json!({"collections": []})
    );
    assert!(!evidence_root.join(".locks").exists());
    let initialized = success(evidence(&missing, &["init", "audit"]));
    assert_eq!(fs::metadata(&missing).unwrap().mode() & 0o777, 0o700);
    assert_eq!(initialized["max_total_bytes"], 256 * 1024 * 1024);
    assert_eq!(initialized["max_snapshots"], 2048);
    assert_eq!(initialized["mcp_access"], "none");
    assert_eq!(initialized["created"], true);
    assert_eq!(
        success(evidence(&missing, &["init", "audit"]))["created"],
        false
    );
    error(
        evidence(&missing, &["init", "audit", "--max-snapshots", "1"]),
        6,
        "invalid_input",
    );
    error(
        evidence(&missing, &["init", "audit", "--mcp-access", "read-only"]),
        6,
        "invalid_input",
    );
    error(
        evidence(&missing, &["init", "large", "--max-bytes", "1073741825"]),
        6,
        "invalid_input",
    );
    let before = files(&missing);
    error(evidence(&missing, &["list", "absent"]), 1, "not_found");
    assert_eq!(files(&missing), before);
}

#[test]
fn delete_missing_collection_does_not_create_state() {
    let parent = TempStateDir::new();
    let missing = parent.path().join("missing/state");
    for target in ["ev_0123456789abcdef", "--all"] {
        error(
            evidence(&missing, &["delete", "nonexistent", target]),
            1,
            "not_found",
        );
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }
}

#[test]
fn offline_import_admission_and_exposure() {
    let state = TempStateDir::new();
    let state = state.path();
    let html = write_input(state, "guide.html", b"<!doctype html><html><body><main><h1>Guide</h1><p>Follow <a href='next.html'>the next guide</a> for the rest of the procedure.</p></main></body></html>");
    let local = success(import_file(state, "imports", &html, &[]));
    let before_budget_failure = files(&state.join("evidence"));
    error(
        import_file(state, "too-small", &html, &["--max-collection-bytes", "1"]),
        8,
        "budget_exceeded",
    );
    assert_eq!(files(&state.join("evidence")), before_budget_failure);
    assert_eq!(local["origin_kind"], "local_import");
    assert_eq!(local["requested_url"], Value::Null);
    assert_eq!(local["final_url"], Value::Null);
    assert_eq!(local["representation_url"], Value::Null);
    assert_eq!(local["status_code"], Value::Null);
    assert_eq!(local["strategy"], "local_import");
    let text = success(evidence(state, &["read", string(&local, "citation")]));
    assert!(
        string(&text, "content").contains("[the next guide](next.html)"),
        "{text}"
    );
    let with_base = success(import_file(
        state,
        "imports",
        &html,
        &["--url", "https://example.org/manual/guide.html"],
    ));
    let text = success(evidence(state, &["read", string(&with_base, "citation")]));
    assert!(
        string(&text, "content").contains("[the next guide](https://example.org/manual/next.html)")
    );
    for url in ["file:///tmp/guide.html", "https://user:secret@example.org/"] {
        error(
            import_file(state, "imports", &html, &["--url", url]),
            6,
            "invalid_input",
        );
    }

    let mut stdin_import = command(state)
        .args([
            "evidence",
            "import",
            "imports",
            "-",
            "--content-type",
            "text/markdown",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_import
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"# Stdin

A regular Markdown document on stdin.
",
        )
        .unwrap();
    let stdin = success(stdin_import.wait_with_output().unwrap());
    assert_eq!(
        stdin["source_bytes"],
        b"# Stdin\n\nA regular Markdown document on stdin.\n".len()
    );
    let read = success(evidence(state, &["read", string(&stdin, "citation")]));
    assert!(string(&read, "content").contains("regular Markdown document on stdin"));

    let link = state.join("symlink");
    symlink(&html, &link).unwrap();
    let empty = write_input(state, "empty.txt", b"");
    let binary = write_input(state, "binary.txt", b"GIF89aabcdef");
    let shell = write_input(state, "shell.html", SHELL);
    let oversized = state.join("oversized.txt");
    File::create(&oversized)
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    for (input, code, kind) in [
        (link.as_path(), 6, "invalid_input"),
        (state, 6, "invalid_input"),
        (empty.as_path(), 6, "invalid_input"),
        (binary.as_path(), 5, "unsupported_content_type"),
        (shell.as_path(), 1, "incomplete_document"),
        (oversized.as_path(), 8, "response_too_large"),
    ] {
        let before = files(&state.join("evidence"));
        error(import_file(state, "rejected", input, &[]), code, kind);
        assert_eq!(files(&state.join("evidence")), before, "{kind}");
    }
    let blank_pdf = write_input(state, "blank.pdf", &build_minimal_text_pdf(&[""]));
    error(
        import_file(state, "rejected", &blank_pdf, &[]),
        1,
        "incomplete_document",
    );

    let mapping =
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CMapType 2 def\n\
        1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
        1 beginbfchar\n<58> <2066>\nendbfchar\nendcmap\n\
        CMapName currentdict /CMap defineresource pop\nend\nend\n";
    let concealed_pdf = common::build_text_pdf(&["X"], Some(mapping));
    let path = write_input(state, "concealed.pdf", &concealed_pdf);
    error(
        import_file(state, "rejected", &path, &[]),
        1,
        "incomplete_document",
    );

    let mixed_pdf = common::build_text_pdf(&["X", "Visible second page"], Some(mapping));
    let path = write_input(state, "mixed.pdf", &mixed_pdf);
    let mixed = success(import_file(state, "imports", &path, &[]));
    let projected = success(evidence(state, &["read", string(&mixed, "citation")]));
    assert!(!string(&projected, "content").contains("## Page 1"));
    assert!(string(&projected, "content").contains("## Page 2"));

    for (collection, access) in [("shared-read", "read-only"), ("shared-write", "read-write")] {
        success(evidence(
            state,
            &["init", collection, "--mcp-access", access],
        ));
        error(
            import_file(state, collection, &state.join("missing-file"), &[]),
            1,
            "evidence_access_denied",
        );
        error(
            import_file(
                state,
                collection,
                &html,
                &["--max-collection-bytes", "123", "--allow-mcp-exposure"],
            ),
            6,
            "invalid_input",
        );
        let receipt = success(import_file(
            state,
            collection,
            &html,
            &["--allow-mcp-exposure"],
        ));
        assert_eq!(receipt["collection"], collection);
    }
}

#[test]
fn recovery_cli_binds_a_private_export_restore_and_purge_to_the_inspected_bytes() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let input = write_input(state, "input.html", HTML.as_bytes());
    let root = state.join("evidence/audit");
    let manifest = root.join("manifest.json");
    success(evidence(
        state,
        &["init", "audit", "--mcp-access", "read-only"],
    ));
    let inspect = || success(evidence(state, &["recover", "audit"]));
    assert_eq!(inspect()["candidates"], json!([]));
    let import = || {
        success(import_file(
            state,
            "audit",
            &input,
            &["--allow-mcp-exposure"],
        ))
    };
    let original = import();
    let citation = string(&original, "citation");
    let read = || success(evidence(state, &["read", citation]));
    let quote = read();
    let forget = |id: &str| {
        let mut value: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        value["snapshots"]
            .as_object_mut()
            .unwrap()
            .remove(id)
            .unwrap();
        fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    };
    let id = string(&original, "snapshot_id");
    forget(id);
    let preserved = files(&root);
    let report = inspect();
    let candidate = &report["candidates"][0];
    assert_eq!(candidate["status"], "intact");
    assert_eq!(candidate["requires_mcp_consent"], true);
    assert_eq!(candidate["id"], id);
    let digest = string(&report, "preview");
    let decide = |preview: &str, args: &[&str]| {
        let mut command = vec!["recover", "audit", "--preview", preview];
        command.extend_from_slice(args);
        evidence(state, &command)
    };
    let export = state.join("export");
    let exported = success(decide(
        digest,
        &["--export", id, "--to", export.to_str().unwrap()],
    ));
    assert_eq!(exported["action"], "export");
    assert_eq!(fs::metadata(&export).unwrap().mode() & 0o777, 0o700);
    let copy = files(&export);
    assert!(copy.values().any(|bytes| bytes == HTML.as_bytes()));
    for (path, bytes) in &copy {
        assert_eq!(
            fs::metadata(export.join(path)).unwrap().mode() & 0o777,
            0o600
        );
        assert!(preserved.values().any(|original| original == bytes));
    }
    assert_eq!(
        candidate["bytes"],
        copy.values().map(Vec::len).sum::<usize>()
    );
    error(
        decide(digest, &["--restore", id]),
        1,
        "evidence_access_denied",
    );
    error(
        decide(&"0".repeat(64), &["--purge", id]),
        8,
        "integrity_mismatch",
    );
    assert_eq!(files(&root), preserved);
    let restored = success(decide(digest, &["--restore", id, "--allow-mcp-exposure"]));
    assert_eq!(restored["action"], "restore");
    assert_eq!(read(), quote);

    // Purging a different unlisted snapshot of the same source must retain the shared blob.
    let second = import();
    let other = string(&second, "snapshot_id");
    forget(other);
    let updated = inspect();
    assert_eq!(updated["candidates"][0]["shared_blob"], true);
    error(decide(digest, &["--purge", other]), 8, "integrity_mismatch");
    let purged = success(decide(string(&updated, "preview"), &["--purge", other]));
    assert_eq!(purged["action"], "purge");
    assert_eq!(inspect()["candidates"], json!([]));
    assert_eq!(read(), quote);
}

#[test]
fn offline_search_read_budgets_and_blob_lifetime() {
    let state = TempStateDir::new();
    let state = state.path();
    let input = write_input(state, "reference.md", "# Guide\n\nA café ☕ checklist.\n\n## Latency\n\nThe latency verification plan includes repeated latency checks.\n\n## Packet Loss\n\nThe packet counters indicate loss and retries.\n".as_bytes());
    success(evidence(state, &["init", "audit", "--max-snapshots", "2"]));
    let first = success(import_file(state, "audit", &input, &[]));
    let second = success(import_file(state, "audit", &input, &[]));
    let first_citation = string(&first, "citation");
    let second_citation = string(&second, "citation");
    assert_ne!(first_citation, second_citation);
    let list = success(evidence(state, &["list", "audit"]));
    assert_eq!(list["snapshot_count"], 2);
    assert_eq!(list["snapshots"].as_array().unwrap().len(), 2);

    let matched = success(evidence(
        state,
        &["search", "audit", "latency", "-n", "2", "--max-bytes", "40"],
    ));
    assert_eq!(matched["match_outcome"], "matched");
    assert_eq!(matched["total_matches"], 2);
    let hits = matched["matches"].as_array().unwrap();
    assert!(string(&hits[0], "snapshot_id") < string(&hits[1], "snapshot_id"));
    for hit in hits {
        assert!(string(hit, "citation").ends_with("#sec:1"));
        let snippet = string(hit, "snippet");
        assert!(snippet.len() <= 40 && snippet.to_ascii_lowercase().contains("latency"));
        assert!(hit["score"].as_f64().unwrap().is_finite());
    }
    let absent = success(evidence(state, &["search", "audit", "inexistent"]));
    assert_eq!(absent["match_outcome"], "no_match");
    assert_eq!(absent["matches"], json!([]));
    for query in ["", "   ", "?!", "-:"] {
        error(
            evidence(state, &["search", "audit", query]),
            6,
            "invalid_input",
        );
    }

    let whole = success(evidence(state, &["read", first_citation]));
    let content = string(&whole, "content");
    let start = content.find("café").unwrap();
    let cited = "café ☕";
    let handle = format!("{first_citation}@{start}..{}", start + cited.len());
    let read = success(evidence(
        state,
        &[
            "read",
            &handle,
            "--offset",
            "1",
            "--max-bytes",
            "3",
            "--verify-blob",
        ],
    ));
    let plain = plain_command(state)
        .args([
            "evidence",
            "read",
            &handle,
            "--offset",
            "1",
            "--max-bytes",
            "3",
            "--verify-blob",
        ])
        .output()
        .unwrap();
    assert!(plain.status.success());
    assert!(plain.stdout.ends_with(b"af\n"));
    assert!(String::from_utf8_lossy(&plain.stderr).contains("Integrity: verified (blob sha256="));
    assert_eq!(read["content"], "af");
    assert_eq!(read["cited_bytes"], cited.len());
    assert_eq!(read["slice_sha256"], sha256_hex(cited.as_bytes()));
    assert_eq!(read["returned_bytes"], 2);
    assert_eq!(read["next_offset"], 3);
    assert_eq!(
        read["integrity"],
        json!({"record_verified":true, "projection_verified":true, "unit_verified":true, "blob_verified":true})
    );
    let next_read = success(evidence(
        state,
        &["read", &handle, "--offset", "3", "--max-bytes", "6"],
    ));
    assert_eq!(next_read["content"], "é ☕");
    assert_eq!(next_read["next_offset"], Value::Null);
    assert_eq!(
        success(evidence(state, &["read", &handle, "--offset", "4"]))["content"],
        " ☕"
    );
    error(
        evidence(state, &["read", &handle, "--offset", "100"]),
        6,
        "invalid_input",
    );

    let before = files(&state.join("evidence"));
    error(
        import_file(state, "audit", &input, &[]),
        8,
        "budget_exceeded",
    );
    assert_eq!(files(&state.join("evidence")), before);
    let root = state.join("evidence");
    let blob = root
        .join("audit/blobs")
        .join(format!("{}.blob", string(&first, "acquired_sha256")));
    let lock = root.join(".locks/audit.lock");
    let lock_inode = fs::metadata(&lock).unwrap().ino();
    let deleted = success(evidence(
        state,
        &["delete", "audit", string(&first, "snapshot_id")],
    ));
    assert_eq!(deleted["remaining_snapshots"], 1);
    assert!(blob.is_file());
    error(evidence(state, &["read", first_citation]), 1, "not_found");
    success(evidence(state, &["read", second_citation, "--verify-blob"]));
    let deleted = success(evidence(
        state,
        &["delete", "audit", string(&second, "snapshot_id")],
    ));
    assert_eq!(deleted["total_bytes"], 0);
    assert!(!blob.exists());
    let deleted = success(evidence(state, &["delete", "audit", "--all"]));
    assert_eq!(deleted["deleted_all"], true);
    assert!(!root.join("audit").exists());
    assert_eq!(fs::metadata(lock).unwrap().ino(), lock_inode);
}

#[tokio::test]
async fn offline_search_snippet_citations_replay_through_cli_and_mcp() {
    use common::{initialize_request, send_rpc};
    use pleb::evidence::{SnippetCitation, MAX_UNITS_PER_SNAPSHOT};

    let directory = TempStateDir::new();
    let state = directory.path();
    success(evidence(
        state,
        &["init", "audit", "--mcp-access", "read-only"],
    ));
    let mut overflow = "## Unrelated\n\nUnrelated content.\n\n".repeat(MAX_UNITS_PER_SNAPSHOT + 1);
    overflow.push_str("Café 🚀 near overflowmarker and its final notes.\n");
    let specimens = [
        (
            "sections.md",
            "# Manual\n\nGeneral notes.\n\n## Procedure\n\nCafé 🚀 near sectionmarker and its details.\n"
                .as_bytes().to_vec(),
            "sectionmarker",
            "sec:1",
        ),
        (
            "pages.pdf",
            build_outlined_text_pdf(
                &[
                    "General notes",
                    "A lead-in before pagemarker and its details",
                ],
                &["Section overview before tocmarker entry"],
            ),
            "pagemarker",
            "page:2",
        ),
        ("overflow.md", overflow.into_bytes(), "overflowmarker", "tail"),
        (
            "document.md",
            "Café 🚀 near documentmarker 船é🚀 and its details.\n"
                .as_bytes()
                .to_vec(),
            "documentmarker",
            "doc",
        ),
    ];
    for (filename, bytes, _, _) in &specimens {
        let path = write_input(state, filename, bytes);
        success(import_file(
            state,
            "audit",
            &path,
            &["--allow-mcp-exposure"],
        ));
    }
    let replay_queries = [
        ("sectionmarker", "sec:1"),
        ("tocmarker", "toc"),
        ("pagemarker", "page:2"),
        ("overflowmarker", "tail"),
        ("documentmarker", "doc"),
    ];
    let mut expected_hits = Vec::new();
    for (query, locator) in replay_queries {
        let arguments = ["search", "audit", query, "--max-bytes", "26"];
        let output = success(evidence(state, &arguments));
        assert_eq!(output["total_matches"], 1, "{query}");
        let hit = &output["matches"][0];
        assert_eq!(hit["locator"], locator);
        let citation = string(hit, "snippet_citation");
        let sliced: SnippetCitation = citation.parse().unwrap();
        assert!(sliced.slice().start > 0, "{citation}");
        assert!(citation.starts_with(&format!("{}@", string(hit, "citation"))));
        let snippet = string(hit, "snippet");
        assert!(snippet.contains(query));
        let read = success(evidence(state, &["read", citation]));
        assert_eq!(read["content"], snippet);
        assert_eq!(read["truncated"], false);
        let absolute_start = read["byte_start"].as_u64().unwrap() as usize;
        assert_eq!(
            absolute_start == sliced.slice().start,
            matches!(locator, "doc" | "toc")
        );

        let plain = plain_command(state)
            .arg("evidence")
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            plain.status.success(),
            "{}",
            String::from_utf8_lossy(&plain.stderr)
        );
        let text = String::from_utf8(plain.stdout).unwrap();
        assert!(
            text.starts_with(&format!(
                "- `{}` (snippet `{citation}`)",
                string(hit, "citation")
            )),
            "{text}"
        );
        assert_eq!(
            text.split_once("\n\n  ").unwrap().1,
            format!("{}\n\n", snippet.replace('\n', "\n  "))
        );
        expected_hits.push((query, hit.clone()));
    }

    for protocol in ["2025-06-18", "2025-03-26"] {
        let mut child = PlebCmd::new(state)
            .with_state_dir_flag()
            .arg("mcp")
            .spawn_piped();
        let mut writer = child.stdin.take().unwrap();
        let mut reader = tokio::io::BufReader::new(child.stdout.take().unwrap());
        let initialized =
            send_rpc(&mut writer, &mut reader, &initialize_request(1, protocol)).await;
        assert_eq!(initialized["result"]["protocolVersion"], protocol);
        for (query, expected) in &expected_hits {
            let search = send_rpc(
                &mut writer,
                &mut reader,
                &mcp_tool_call(
                    2,
                    "pleb_evidence",
                    json!({
                        "action": "search", "collection": "audit", "query": query, "max_bytes": 26,
                    }),
                ),
            )
            .await;
            let result = &search["result"];
            assert_eq!(result["isError"], false, "{search}");
            let metadata = if protocol == "2025-06-18" {
                result["structuredContent"].clone()
            } else {
                serde_json::from_str(string(&result["content"][0], "text")).unwrap()
            };
            assert_eq!(metadata["total_matches"], 1);
            assert_eq!(&metadata["matches"][0], expected);
            let hit = &metadata["matches"][0];
            if protocol == "2025-06-18" {
                let text = string(&result["content"][0], "text");
                assert!(
                    text.contains(&format!(
                        "[1] {} (snippet {})",
                        string(hit, "citation"),
                        string(hit, "snippet_citation")
                    )) && text.contains(string(hit, "snippet"))
                );
            }
            let read = send_rpc(
                &mut writer,
                &mut reader,
                &mcp_tool_call(
                    3,
                    "pleb_evidence",
                    json!({
                        "action": "read", "citation": hit["snippet_citation"],
                    }),
                ),
            )
            .await;
            let result = &read["result"];
            assert_eq!(result["isError"], false, "{read}");
            if protocol == "2025-06-18" {
                assert_eq!(
                    common::page_meta(result)["citation"],
                    hit["snippet_citation"]
                );
                assert_eq!(common::page_text(result), string(hit, "snippet"));
                continue;
            }
            let (header, body) = string(&result["content"][0], "text")
                .split_once("\n\n")
                .unwrap();
            assert!(header.starts_with(&format!("Citation: {}\n", string(hit, "snippet_citation"))));
            assert_eq!(body, string(hit, "snippet"));
        }
        drop(writer);
        assert!(child.wait().await.unwrap().success());
    }
}

#[test]
fn offline_diff_aligns_shifted_headings_and_bounds_utf8_output() {
    let state = TempStateDir::new();
    let state = state.path();
    let before = write_input(state, "before.md", b"# Guide\n\nIntro.\n\n## Target\n\nThe exact cited quotation stays the same. Old sibling sentence.\n\n## Retired\n\nOld instructions.\n\n## Stable\n\nSame instructions.\n");
    let after = write_input(state, "after.md", "# Guide\n\nIntro.\n\n## Added\n\nNew material.\n\n## Target\n\nThe exact cited quotation stays the same. New café sibling sentence.\n\n## Stable\n\nSame instructions.\n".as_bytes());
    let url = "https://example.org/guide.md";
    let old = success(import_file(state, "audit", &before, &["--url", url]));
    let new = success(import_file(state, "audit", &after, &["--url", url]));
    let old_id = string(&old, "snapshot_id");
    let new_id = string(&new, "snapshot_id");
    let old_slice = format!("cite:audit/{old_id}#sec:1@0..30");
    let new_slice = format!("cite:audit/{new_id}#sec:2@0..30");
    let literal = success(evidence(state, &["diff", &old_slice, &new_slice]));
    assert_eq!(literal["source_bytes_changed"], true);
    assert_eq!(literal["projected_text_changed"], true);
    assert_eq!(literal["passage_changed"], false);
    assert_eq!(literal["left_slice_sha256"], literal["right_slice_sha256"]);
    assert_eq!(literal["line_diff"], "");
    let whole_left = format!("audit/{old_id}");
    let whole_right = format!("audit/{new_id}");
    let aligned = success(evidence(
        state,
        &["diff", &whole_left, &whole_right, "--max-bytes", "40"],
    ));
    let changed = &aligned["changed_units"][0];
    assert_eq!(changed["left"]["locator"], "sec:1");
    assert_eq!(changed["right"]["locator"], "sec:2");
    assert!(string(changed, "line_diff").len() <= 40);
    assert_eq!(changed["line_diff_truncated"], true);
    assert_eq!(aligned["added_units"][0]["heading"], "Added");
    assert_eq!(aligned["removed_units"][0]["heading"], "Retired");
    assert_eq!(aligned["unchanged_unit_count"], 2);
    let latest = success(evidence(
        state,
        &[
            "diff",
            "--collection",
            "audit",
            "--url",
            "https://EXAMPLE.ORG:443/guide.md",
        ],
    ));
    assert_eq!(latest["changed_units"][0]["left"]["heading"], "Target");
    assert_ne!(latest["left_citation"], latest["right_citation"]);
    let mixed = error(
        evidence(state, &["diff", &old_slice, &whole_right]),
        6,
        "invalid_input",
    );
    assert!(string(&mixed, "hint").contains("two cite:"));
    let missing = error(
        evidence(state, &["read", &format!("cite:{whole_left}#sec:99")]),
        1,
        "not_found",
    );
    assert!(string(&missing, "hint").contains("evidence outline"));
    error(
        evidence(
            state,
            &[
                "diff",
                "--collection",
                "audit",
                "--url",
                "https://example.org/no-snapshots",
            ],
        ),
        1,
        "not_found",
    );
    let literal_documents = success(evidence(
        state,
        &[
            "diff",
            &format!("cite:{whole_left}"),
            &format!("cite:{whole_right}"),
        ],
    ));
    assert_eq!(literal_documents["passage_changed"], true);
    assert_ne!(
        literal_documents["left_slice_sha256"],
        literal_documents["right_slice_sha256"]
    );

    let repeated = write_input(
        state,
        "repeated.md",
        b"# Parent\n\n## Repeated\n\nOne.\n\n## Repeated\n\nTwo.\n",
    );
    let fewer = write_input(state, "fewer.md", b"# Parent\n\n## Repeated\n\nTwo.\n");
    let left = success(import_file(state, "z", &repeated, &[]));
    let right = success(import_file(state, "a", &fewer, &[]));
    let comparison = success(evidence(
        state,
        &[
            "diff",
            &format!("z/{}", left["snapshot_id"].as_str().unwrap()),
            &format!("a/{}", right["snapshot_id"].as_str().unwrap()),
        ],
    ));
    assert_eq!(
        comparison["ambiguous_units"][0]["left"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        comparison["ambiguous_units"][0]["right"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(comparison["changed_units"], json!([]));
}

#[tokio::test]
async fn offline_reextracted_diff_citations_reopen_archived_setext_bytes() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let collection = "audit".parse().unwrap();
    success(evidence(state, &["init", "audit"]));
    let store = EvidenceStore::open_existing(state).unwrap().unwrap();
    let recipe = ProjectionRecipe::PlainText { content_type: None };

    let lead = "# Lead\n\n";
    let setext = "Multiline\nSetext title\n======\n\n";
    let old_beta = "# Beta\n\nOld café.\n\n";
    let new_beta = "# Beta\n\nNew café.\n\n";
    let retired = "## Retired\n\nRetired.";
    let added = "## Added\n\nAdded.";
    let before = format!("{lead}{setext}{old_beta}{retired}");
    let after = format!("{lead}{new_beta}{added}");
    let save = |text: &str, units_hint| {
        store
            .commit_snapshot(
                &collection,
                CommitSnapshot {
                    origin_kind: OriginKind::LocalImport,
                    requested_url: None,
                    final_url: None,
                    representation_url: None,
                    status_code: None,
                    content_type: None,
                    strategy: "local_import",
                    raw_bytes: text.as_bytes(),
                    recipe: &recipe,
                    projected: &pleb::fetch::ProjectedRepresentation {
                        document: pleb::extract::ExtractedDocument {
                            content: text.into(),
                            ..Default::default()
                        },
                        content_outcome: pleb::fetch::ContentOutcome::Complete,
                        units_hint,
                        large_hydration_payload: false,
                    },
                },
            )
            .unwrap()
    };
    // Explicit spans model the archived scanner folding Setext into Lead.
    let archived = save(
        &before,
        ProjectionUnitsHint::OpenApi {
            spans: [
                (0, "Lead", "h:lead#0"),
                (lead.len() + setext.len(), "Beta", "h:beta#0"),
                (
                    lead.len() + setext.len() + old_beta.len(),
                    "Retired",
                    "h:beta/retired#0",
                ),
            ]
            .into_iter()
            .map(|(byte_start, heading, alignment_key)| ProjectionUnitStart {
                byte_start,
                heading: heading.into(),
                alignment_key: alignment_key.into(),
            })
            .collect(),
        },
    );
    let current = save(&after, ProjectionUnitsHint::Markdown);
    assert_eq!(archived.units[1].heading, "Beta");
    let left = format!("audit/{}", archived.snapshot_id);
    let right = format!("audit/{}", current.snapshot_id);
    let reopen = |output: &Value, field, expected: &str| {
        let citation = string(output, field);
        let read = success(evidence(state, &["read", citation]));
        assert_eq!(read["content"], expected, "{citation}");
        assert_eq!(read["slice_sha256"], sha256_hex(expected.as_bytes()));
    };

    for (suffix, before, after) in [("", old_beta, new_beta), ("@0..6", "# Beta", "# Beta")] {
        let left_beta = format!("cite:{left}#sec:1{suffix}");
        let right_beta = format!("cite:{right}#sec:1{suffix}");
        let diff = success(evidence(
            state,
            &["diff", &left_beta, &right_beta, "--reextract"],
        ));
        assert_eq!(diff["comparison_mode"], "reextracted");
        assert_eq!(diff["left_citation"], left_beta);
        assert_eq!(diff["right_citation"], right_beta);
        reopen(&diff, "left_citation", before);
        reopen(&diff, "right_citation", after);
        assert_eq!(diff["left_slice_sha256"], sha256_hex(before.as_bytes()));
        assert_eq!(diff["right_slice_sha256"], sha256_hex(after.as_bytes()));
    }

    let diff = success(evidence(state, &["diff", &left, &right, "--reextract"]));
    reopen(&diff, "left_citation", &before);
    reopen(&diff, "right_citation", &after);
    assert_eq!(diff["changed_units"].as_array().unwrap().len(), 1);
    assert_eq!(diff["added_units"].as_array().unwrap().len(), 1);
    assert_eq!(diff["removed_units"].as_array().unwrap().len(), 2);
    assert_eq!(diff["ambiguous_units"], json!([]));
    let changed = &diff["changed_units"][0];
    assert_eq!(changed["left"]["locator"], "sec:2");
    assert_eq!(changed["left"]["citation"], format!("cite:{left}#sec:1"));
    reopen(&changed["left"], "citation", old_beta);
    reopen(&changed["right"], "citation", new_beta);
    reopen(&diff["added_units"][0], "citation", added);
    for unit in diff["removed_units"].as_array().unwrap() {
        let expected = match string(unit, "heading") {
            "Multiline Setext title" => {
                assert_eq!(
                    unit["citation"],
                    format!(
                        "cite:{left}#doc@{}..{}",
                        lead.len(),
                        lead.len() + setext.len()
                    )
                );
                setext
            }
            "Retired" => retired,
            heading => panic!("unexpected removed heading {heading}"),
        };
        reopen(unit, "citation", expected);
    }
}

#[test]
fn offline_reextracted_diff_resolves_renumbered_headings_and_shifted_archived_spans() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let collection = "audit".parse().unwrap();
    success(evidence(state, &["init", "audit"]));
    let store = EvidenceStore::open_existing(state).unwrap().unwrap();
    let recipe = ProjectionRecipe::PlainText { content_type: None };
    let archived_lead = "# Parent\n\nShort.\n\n<!--\n";
    let removed = "## Status\n\nHidden.\n-->\n\n";
    let visible = "## Status\n\nVisible.\n\n";
    let old_tail = "## Before\n\nOld.";
    let new_tail = "## Before\n\nRe-extracted.";
    let archived = format!("{archived_lead}{removed}{visible}{old_tail}");
    let raw =
        format!("# Parent\n\nA longer opening paragraph.\n\n<!--\n{removed}{visible}{new_tail}");
    let save = |raw: &str, text: &str, units_hint| {
        store
            .commit_snapshot(
                &collection,
                CommitSnapshot {
                    origin_kind: OriginKind::LocalImport,
                    requested_url: None,
                    final_url: None,
                    representation_url: None,
                    status_code: None,
                    content_type: None,
                    strategy: "local_import",
                    raw_bytes: raw.as_bytes(),
                    recipe: &recipe,
                    projected: &pleb::fetch::ProjectedRepresentation {
                        document: pleb::extract::ExtractedDocument {
                            content: text.into(),
                            ..Default::default()
                        },
                        content_outcome: pleb::fetch::ContentOutcome::Complete,
                        units_hint,
                        large_hydration_payload: false,
                    },
                },
            )
            .unwrap()
    };
    let left = save(
        &raw,
        &archived,
        ProjectionUnitsHint::OpenApi {
            spans: [
                (0, "Parent", "h:parent#0"),
                (archived_lead.len(), "Status", "h:parent/status#0"),
                (
                    archived_lead.len() + removed.len(),
                    "Status",
                    "h:parent/status#1",
                ),
                (
                    archived_lead.len() + removed.len() + visible.len(),
                    "Before",
                    "h:parent/before#0",
                ),
            ]
            .into_iter()
            .map(|(byte_start, heading, alignment_key)| ProjectionUnitStart {
                byte_start,
                heading: heading.into(),
                alignment_key: alignment_key.into(),
            })
            .collect(),
        },
    );
    let right_raw = "# Parent\n\n## Status\n\nCurrent.\n\n## Before\n\nCurrent.";
    let right = save(right_raw, right_raw, ProjectionUnitsHint::Markdown);
    let left_ref = format!("audit/{}", left.snapshot_id);
    let right_ref = format!("audit/{}", right.snapshot_id);
    let hidden = format!("cite:{left_ref}#sec:1");
    let original = format!("cite:{left_ref}#sec:2");
    let current = format!("cite:{right_ref}#sec:1");
    error(
        evidence(state, &["diff", &hidden, &current, "--reextract"]),
        6,
        "invalid_citation",
    );
    let passage = success(evidence(
        state,
        &["diff", &original, &current, "--reextract"],
    ));
    assert_eq!(passage["left_citation"], original);
    assert_eq!(passage["left_slice_sha256"], sha256_hex(visible.as_bytes()));

    let snapshot = success(evidence(
        state,
        &["diff", &left_ref, &right_ref, "--reextract"],
    ));
    let changed = snapshot["changed_units"].as_array().unwrap();
    let left_unit = |heading: &str| {
        &changed
            .iter()
            .find(|unit| unit["left"]["heading"] == heading)
            .unwrap()["left"]
    };
    assert_eq!(left_unit("Status")["citation"], original);
    assert_eq!(left_unit("Status")["locator"], "sec:1");
    let read = success(evidence(
        state,
        &["read", string(left_unit("Status"), "citation")],
    ));
    assert_eq!(read["content"], visible);
    let archived_tail = format!("cite:{left_ref}#sec:3");
    let current_tail = format!("cite:{right_ref}#sec:2");
    let changed_passage = success(evidence(
        state,
        &["diff", &archived_tail, &current_tail, "--reextract"],
    ));
    assert_eq!(
        changed_passage["left_citation"],
        left_unit("Before")["citation"]
    );
    assert_eq!(
        changed_passage["left_citation"],
        format!("{left_ref}#sec:2 (re-extracted only)")
    );
    assert!(string(left_unit("Before"), "citation").ends_with("(re-extracted only)"));
    assert!(string(&snapshot, "left_citation").ends_with("(re-extracted only)"));
}

#[tokio::test]
async fn offline_reextract_reproduces_html_mirror_forge_openapi_and_pdf() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let collection: CollectionName = "replay".parse().unwrap();
    success(evidence(state, &["init", "replay"]));
    let store = EvidenceStore::open_existing(state).unwrap().unwrap();
    let pdf = build_minimal_text_pdf(&["Verified archival PDF receipt", "Physical page two"]);
    let html_url = "https://example.org/docs/guide";
    let samples = [
        (
            HTML.as_bytes(),
            ProjectionRecipe::Html {
                base_url: Some(html_url.into()),
            },
            "text/html",
            "Architecture",
        ),
        (
            b"# Guide\n\nSee [the next page](next.md).\n".as_slice(),
            ProjectionRecipe::MarkdownMirror {
                html_final_url: html_url.into(),
                mirror_url: "https://example.org/mirror/guide.md".into(),
                is_paid_content: false,
            },
            "text/markdown",
            "/mirror/next.md",
        ),
        (
            b"fn main() {}\n".as_slice(),
            ProjectionRecipe::RawForgeCode {
                filename: "main.rs".into(),
                language: Some("rust".into()),
            },
            "text/plain",
            "```rust",
        ),
        (
            b"# Forge\n\n[the next page](next.md).\n".as_slice(),
            ProjectionRecipe::RawForgeMarkdown {
                raw_url: "https://example.org/raw/guide.md".into(),
                logical_url: html_url.into(),
            },
            "text/plain",
            "/docs/next.md",
        ),
        (
            OPEN_API,
            ProjectionRecipe::StructuredData {
                base_url: None,
                content_type: Some("application/json".into()),
            },
            "application/json",
            "GET /pets",
        ),
        (
            pdf.as_slice(),
            ProjectionRecipe::Pdf,
            "application/pdf",
            "Verified archival PDF receipt",
        ),
    ];
    for (bytes, recipe, mime, expected) in samples {
        let projected = project_representation_offline(
            Some(Path::new(BINARY)),
            bytes,
            &recipe,
            Some(mime),
            &CanonicalExtractOptions::canonical().to_extract_options(),
        )
        .await
        .unwrap();
        assert!(projected.document.content.contains(expected), "{recipe:?}");
        let record = store
            .commit_snapshot(
                &collection,
                CommitSnapshot {
                    origin_kind: OriginKind::LocalImport,
                    requested_url: None,
                    final_url: None,
                    representation_url: None,
                    status_code: None,
                    content_type: Some(mime),
                    strategy: "local_import",
                    raw_bytes: bytes,
                    recipe: &recipe,
                    projected: &projected,
                },
            )
            .unwrap();
        let before = files(&state.join("evidence"));
        let citation = format!("cite:replay/{}#doc", record.snapshot_id);
        let diff = success(evidence(
            state,
            &["diff", &citation, &citation, "--reextract"],
        ));
        assert_eq!(diff["comparison_mode"], "reextracted");
        assert_eq!(diff["left_slice_sha256"], record.projected_sha256);
        assert_eq!(diff["right_slice_sha256"], record.projected_sha256);
        assert_eq!(diff["projected_text_changed"], false);
        assert_eq!(files(&state.join("evidence")), before);
    }
    let path = write_input(state, "receipt.pdf", &pdf);
    let receipt = success(import_file(state, "replay", &path, &[]));
    let page = format!(
        "cite:replay/{}#page:2",
        receipt["snapshot_id"].as_str().unwrap()
    );
    let read = success(evidence(state, &["read", &page, "--verify-blob"]));
    assert!(string(&read, "content").contains("Physical page two"));
}

#[derive(Clone)]
struct Response {
    status: &'static str,
    content_type: &'static str,
    headers: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn pdf(body: Vec<u8>) -> Self {
        Self {
            status: "200 OK",
            content_type: "application/pdf",
            headers: "",
            body,
        }
    }

    fn html(body: &str, headers: &'static str) -> Self {
        Self {
            status: "200 OK",
            content_type: "text/html; charset=utf-8",
            headers,
            body: body.as_bytes().to_vec(),
        }
    }
}

struct PausedReply {
    requested: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

struct Origin {
    server: MockHttpServer,
    base: String,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    routes: Arc<Mutex<BTreeMap<String, Response>>>,
    paused_replies: Arc<Mutex<BTreeMap<String, PausedReply>>>,
    first_replies: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl Origin {
    async fn start() -> Self {
        let routes = Arc::new(Mutex::new(BTreeMap::<String, Response>::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let paused_replies = Arc::new(Mutex::new(BTreeMap::<String, PausedReply>::new()));
        let first_replies = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
        let (s_routes, s_reqs, s_paused, s_first) = (
            Arc::clone(&routes),
            Arc::clone(&requests),
            Arc::clone(&paused_replies),
            Arc::clone(&first_replies),
        );
        let server = MockHttpServer::spawn_async(move |req| {
            let (routes, requests, paused_replies, first_replies) = (
                Arc::clone(&s_routes),
                Arc::clone(&s_reqs),
                Arc::clone(&s_paused),
                Arc::clone(&s_first),
            );
            async move {
                requests
                    .lock()
                    .unwrap()
                    .push((req.path.clone(), req.raw.clone()));
                if let Some(first) = first_replies.lock().unwrap().remove(&req.path) {
                    return MockHttpResponse::raw(first);
                }
                let paused = paused_replies.lock().unwrap().remove(&req.path);
                if let Some(paused) = paused {
                    let _ = paused.requested.send(());
                    if paused.resume.await.is_err() {
                        return MockHttpResponse::drop_socket();
                    }
                }
                let response = routes
                    .lock()
                    .unwrap()
                    .get(&req.path)
                    .cloned()
                    .unwrap_or_else(|| {
                        if req.path == "/robots.txt" {
                            Response {
                                status: "200 OK",
                                content_type: "text/plain",
                                headers: "",
                                body: b"User-agent: *\nDisallow: /blocked\n".to_vec(),
                            }
                        } else {
                            Response {
                                status: "404 Not Found",
                                content_type: "text/plain",
                                headers: "",
                                body: Vec::new(),
                            }
                        }
                    });
                let extra: Vec<(&str, &str)> = response
                    .headers
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim(), v.trim()))
                    .collect();
                MockHttpResponse::raw(http_response(
                    response.status,
                    response.content_type,
                    &extra,
                    &response.body,
                ))
            }
        })
        .await;
        let base = server.base_url().to_owned();
        Self {
            server,
            base,
            requests,
            routes,
            paused_replies,
            first_replies,
        }
    }

    fn serve(&self, path: &str, response: Response) {
        self.routes.lock().unwrap().insert(path.into(), response);
    }

    fn pause_reply(&self, path: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (requested, received) = oneshot::channel();
        let (send, resume) = oneshot::channel();
        assert!(self
            .paused_replies
            .lock()
            .unwrap()
            .insert(path.into(), PausedReply { requested, resume })
            .is_none());
        (received, send)
    }

    fn url(&self, path: &str) -> String {
        self.server.url(path)
    }
}

fn real_runtime(state_dir: &Path) -> RuntimeConfig {
    configure_environment();
    let mut cfg = test_runtime_config(state_dir);
    cfg.no_web_bot_auth = false;
    cfg.daemon_executable = Some(BINARY.into());
    cfg.pdf_worker_executable = Some(BINARY.into());
    cfg.allow_local_mcp_batch_for_tests = true;
    cfg.allow_local_page_cache_for_tests = true;
    cfg
}

async fn warm_cache(context: &RuntimeContext, url: &str) {
    let options = FetchOptions {
        render: RenderMode::Cronet,
        ..FetchOptions::default()
    };
    assert!(!fetch_document(context, url, &options).await.unwrap().cached);
    assert!(fetch_document(context, url, &options).await.unwrap().cached);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn localhost_golden_replay_survives_session_clear_and_origin_shutdown() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let context = RuntimeContext::new(real_runtime(state)).unwrap();
    let origin = Origin::start().await;
    origin.serve(
        "/guide",
        Response::html(HTML, "Cache-Control: public, max-age=3600\r\n"),
    );
    let url = origin.url("/guide");
    let collection = "audit".parse().unwrap();
    // An ordinary network answer would drop this hint. A capture must leave it alone.
    let site = pleb::policy::SiteCache::key(&url::Url::parse(&url).unwrap());
    context.site_cache.record(&site, "cef");
    let receipt = capture_public_snapshot(&context, &collection, &url, None, None, McpAccess::None)
        .await
        .unwrap();
    assert_eq!(page_cache_stats(state).entries, 0);
    assert!(context.site_cache.get(&site).is_some());
    // The local cache opt-in is available only to library test contexts. Exercise
    // the real CLI fetch as well, then populate its cache through the same fetch operation.
    let cli_fetch = success(
        command(state)
            .args(["fetch", &url, "--render", "cronet", "--no-daemon"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        cli_fetch["acquired_sha256"],
        receipt.provenance.acquired_sha256
    );
    warm_cache(&context, &url).await;
    assert_eq!(page_cache_stats(state).entries, 1);
    let section = receipt
        .units
        .iter()
        .find(|unit| unit.heading == "Architecture")
        .unwrap();
    assert_eq!(section.locator, "sec:1");
    let projected = EvidenceStore::open_existing(state)
        .unwrap()
        .unwrap()
        .read_snapshot_and_projection(&collection, &receipt.snapshot_id, false)
        .unwrap()
        .projection;
    let expected = &projected[section.byte_start..section.byte_end];
    assert!(
        expected.contains("The durable projection records café latency and verification details.")
    );
    origin.serve(
        "/guide",
        Response::html(&HTML.replace("durable projection", "altered origin"), ""),
    );
    let fresh = fetch_document(
        &context,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            no_cache: true,
            ..FetchOptions::default()
        },
    )
    .await
    .unwrap();
    assert_ne!(fresh.acquired_sha256, receipt.provenance.acquired_sha256);
    drop(origin);

    let before = files(&state.join("evidence"));
    success(command(state).args(["session", "clear"]).output().unwrap());
    assert!(!state.join("page-cache").exists());
    assert_eq!(files(&state.join("evidence")), before);
    let read = success(evidence(
        state,
        &["read", &section.citation, "--verify-blob"],
    ));
    assert_eq!(read["content"], expected);
    assert_eq!(read["slice_sha256"], sha256_hex(expected.as_bytes()));
    assert_eq!(
        read["provenance"],
        serde_json::to_value(&receipt.provenance).unwrap()
    );
    assert_eq!(read["provenance"]["requested_url"], url);
    assert_eq!(read["provenance"]["final_url"], url);
    assert_eq!(read["provenance"]["status_code"], 200);
    assert_eq!(
        read["integrity"],
        json!({"record_verified":true, "projection_verified":true, "unit_verified":true, "blob_verified":true})
    );
}

#[tokio::test]
async fn localhost_capture_never_retries_disallowed_headers_after_a_short_body() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    let collection = "audit".parse().unwrap();
    for status in ["200 OK", "503 Service Unavailable"] {
        let path = format!("/short-{}", &status[..3]);
        origin.serve(&path, Response::html(HTML, ""));
        origin.first_replies.lock().unwrap().insert(
            path.clone(),
            format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\nSet-Cookie: sid=1\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nshort").into_bytes(),
        );
        let error = capture_public_snapshot(
            &context,
            &collection,
            &origin.url(&path),
            None,
            None,
            McpAccess::None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), "invalid_input", "{error}");
        assert!(error.to_string().contains(&format!(
            "pleb fetch --raw '{}' | pleb evidence import audit -",
            origin.url(&path)
        )));
        assert!(error.to_string().contains("--content-type 'text/html'"));
        assert_refusal(
            error.to_string(),
            "public capture refused (set_cookie): response set a cookie",
        );
        assert_eq!(
            origin
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(requested, _)| requested == &path)
                .count(),
            1,
        );
        assert!(!state.path().join("evidence").exists());
    }
}

#[tokio::test]
async fn localhost_capture_keeps_a_header_confirmed_challenge_after_a_short_body() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    let collection = "audit".parse().unwrap();
    let cache_headers = "Cache-Control: public, max-age=60\r\n";
    for (path, status, challenge, privacy) in [
        (
            "/cookie",
            "403 Forbidden",
            "CF-Mitigated: challenge",
            "Set-Cookie: sid=1\r\n",
        ),
        (
            "/public",
            "403 Forbidden",
            "CF-Mitigated: challenge",
            cache_headers,
        ),
        (
            "/waf",
            "503 Service Unavailable",
            "X-Amzn-Waf-Action: challenge",
            cache_headers,
        ),
    ] {
        let first_reply = || {
            format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{challenge}\r\n{privacy}Content-Length: 1000\r\nConnection: close\r\n\r\nshort").into_bytes()
        };
        origin.serve(path, Response::html(HTML, cache_headers));
        origin
            .first_replies
            .lock()
            .unwrap()
            .insert(path.into(), first_reply());
        let url = origin.url(path);
        let expected_status: u16 = status[..3].parse().unwrap();
        let error =
            capture_public_snapshot(&context, &collection, &url, None, None, McpAccess::None)
                .await
                .unwrap_err();
        assert_eq!(error.kind(), "challenge", "{error}");
        assert_eq!(error.exit_code(), 2);
        assert!(matches!(
            error,
            pleb::evidence::EvidenceError::Fetch(pleb::fetch::FetchError::Challenge {
                url: challenged_url,
                status: challenged_status,
                ..
            }) if challenged_url == origin.base && challenged_status == expected_status
        ));
        assert_eq!(
            origin
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(requested, _)| requested == path)
                .count(),
            1,
        );
        assert!(!state.path().join("evidence").exists());

        #[cfg(feature = "cronet")]
        {
            use pleb::transport::{transport_error_kind, RequestHeaderOptions, TransportErrorKind};
            let path = format!("{path}-cronet");
            origin.serve(&path, Response::html(HTML, cache_headers));
            origin
                .first_replies
                .lock()
                .unwrap()
                .insert(path.clone(), first_reply());
            let error = context
                .client()
                .unwrap()
                .get_with_request_options(
                    &origin.url(&path),
                    context.config.timeout,
                    4096,
                    &RequestHeaderOptions {
                        disable_redirects: true,
                        require_public_capture_headers: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(
                transport_error_kind(&error),
                Some(TransportErrorKind::ChallengeBlocked)
            );
            assert_eq!(
                origin
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(requested, _)| requested == &path)
                    .count(),
                1,
            );
        }
    }
}

#[tokio::test]
async fn localhost_capture_reports_the_challenged_redirect_hop() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    origin.serve(
        "/start",
        Response {
            status: "302 Found",
            content_type: "text/plain",
            headers: "Location: /challenge\r\nCache-Control: public, max-age=60\r\n",
            body: Vec::new(),
        },
    );
    origin.serve(
        "/challenge",
        Response::html(HTML, "Cache-Control: public, max-age=60\r\n"),
    );
    origin.first_replies.lock().unwrap().insert(
        "/challenge".into(),
        b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nCF-Mitigated: challenge\r\nCache-Control: public, max-age=60\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nshort".to_vec(),
    );
    let error = capture_public_snapshot(
        &context,
        &"audit".parse().unwrap(),
        &origin.url("/start"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), "challenge");
    assert_eq!(error.exit_code(), 2);
    assert!(matches!(
        error,
        pleb::evidence::EvidenceError::Fetch(pleb::fetch::FetchError::Challenge {
            url: challenged_url,
            status: 403,
            ..
        }) if challenged_url == origin.base
    ));
    let requests = origin.requests.lock().unwrap();
    for path in ["/start", "/challenge"] {
        assert_eq!(
            requests
                .iter()
                .filter(|(requested, _)| requested == path)
                .count(),
            1
        );
    }
    assert!(!state.path().join("evidence").exists());
}

#[tokio::test]
async fn localhost_capture_refuses_the_first_redirect_hop_without_following_it() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    origin.serve(
        "/redirect",
        Response {
            status: "302 Found",
            content_type: "text/plain",
            headers: "Location: /clean?token=redirect_secret\r\nCache-Control: no-store\r\n",
            body: Vec::new(),
        },
    );
    origin.serve("/clean?token=redirect_secret", Response::html(HTML, ""));
    let error = capture_public_snapshot(
        &context,
        &"audit".parse().unwrap(),
        &origin.url("/redirect"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), "invalid_input");
    assert_refusal(
        error.to_string(),
        "public capture refused (no_store): response forbids storage (no-store)",
    );
    {
        let requests = origin.requests.lock().unwrap();
        let content_requests: Vec<_> = requests
            .iter()
            .map(|(path, _)| path.as_str())
            .filter(|path| *path != "/robots.txt")
            .collect();
        assert_eq!(content_requests, ["/redirect"]);
    }

    // Standard stateless GETs may follow the redirect, but its refusal still
    // disqualifies the fresh final response from anonymous cache admission.
    use pleb::policy::page_cache::PublicCaptureRefusal;
    use pleb::transport::{RequestHeaderOptions, TransportClient};
    let client = TransportClient::new_anonymous_cookieless(None, context.config.timeout).unwrap();
    let response = client
        .get_with_request_options(
            &origin.url("/redirect"),
            context.config.timeout,
            4096,
            &RequestHeaderOptions {
                stateless_anonymous: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        response.final_url,
        origin.url("/clean?token=redirect_secret")
    );
    assert!(response.cache_evidence.cache_control.is_empty());
    assert_eq!(
        response.cache_evidence.first_refusal,
        Some(PublicCaptureRefusal::NoStore)
    );
    assert!(response.cache_evidence.disqualified_any_hop);
    assert!(!state.path().join("evidence").exists());
}

#[tokio::test]
async fn localhost_capture_preserves_a_markdown_mirror_refusal() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    origin.serve(
        "/guide",
        Response::html(
            HTML,
            "Link: </guide.md>; rel=\"alternate\"; type=\"text/markdown\"\r\n",
        ),
    );
    origin.serve(
        "/guide.md",
        Response {
            status: "200 OK",
            content_type: "text/markdown",
            headers: "Cache-Control: private\r\n",
            body: b"# Guide\n\nPrivate Markdown mirror.".to_vec(),
        },
    );
    let error = capture_public_snapshot(
        &context,
        &"audit".parse().unwrap(),
        &origin.url("/guide"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), "invalid_input");
    assert_eq!(
        error.to_string(),
        "public capture refused (private): response is marked private"
    );
    assert!(!state.path().join("evidence").exists());
}

#[tokio::test]
async fn localhost_transport_refuses_credentials_and_cookie_transport() {
    use pleb::transport::{
        transport_error_kind, RequestHeaderOptions, TransportClient, TransportErrorKind,
        WebBotAuthHeaders,
    };

    let state = TempStateDir::new();
    let timeout = real_runtime(state.path()).timeout;
    let origin = Origin::start().await;
    origin.serve(
        "/credentials",
        Response::html(HTML, "Cache-Control: no-store\r\n"),
    );
    let url = origin.url("/credentials");
    let mut userinfo_url = url::Url::parse(&url).unwrap();
    userinfo_url.set_username("secret_user").unwrap();
    userinfo_url.set_password(Some("secret_password")).unwrap();
    let client = TransportClient::new_http1(None, timeout).unwrap();
    let capture = RequestHeaderOptions {
        stateless_anonymous: true,
        require_public_capture_headers: true,
        ..Default::default()
    };
    for (url, options, message) in [
        (
            userinfo_url.as_str(),
            capture.clone(),
            "public capture refused (authenticated_request): request carried credentials or signature",
        ),
        (
            url.as_str(),
            RequestHeaderOptions {
                web_bot_auth: Some(WebBotAuthHeaders {
                    signature: "secret_signature".into(),
                    signature_input: "secret_input".into(),
                    signature_agent: "secret_agent".into(),
                }),
                ..capture.clone()
            },
            "public capture refused (authenticated_request): request carried credentials or signature",
        ),
        (
            url.as_str(),
            RequestHeaderOptions {
                disable_redirects: true,
                stateless_anonymous: false,
                ..capture
            },
            "public capture refused (transport_used_cookies): transport used cookies",
        ),
    ] {
        let error = client
            .get_with_request_options(url, timeout, 4096, &options)
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&error),
            Some(TransportErrorKind::PublicCaptureDisallowed)
        );
        assert_refusal(error.to_string(), message);
    }
}

#[tokio::test]
async fn localhost_capture_prefers_a_body_confirmed_challenge_to_a_refusal() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    for status in ["403 Forbidden", "503 Service Unavailable"] {
        let path = format!("/body-challenge-{}", &status[..3]);
        origin.serve(
            &path,
            Response {
                status,
                content_type: "text/html",
                headers:
                    "Cache-Control: no-store\r\nSet-Cookie: secret_session=secret_cookie_value\r\n",
                body: b"<html><title>Just a moment...</title></html>".to_vec(),
            },
        );
        let error = capture_public_snapshot(
            &context,
            &"audit".parse().unwrap(),
            &origin.url(&path),
            None,
            None,
            McpAccess::None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), "challenge", "{error}");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(
            origin
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(requested, _)| requested == &path)
                .count(),
            1
        );
    }
    assert!(!state.path().join("evidence").exists());
}

#[tokio::test]
async fn localhost_ordinary_transports_report_challenges_before_reading_failed_or_oversized_bodies()
{
    use pleb::transport::{transport_error_kind, TransportClient, TransportErrorKind};

    let state = TempStateDir::new();
    let config = real_runtime(state.path());
    let origin = Origin::start().await;
    let timeout = config.timeout;
    let ctx_client = RuntimeContext::new(config).unwrap().client().unwrap();
    let http1_client = TransportClient::new_http1(None, timeout).unwrap();
    let clients: [&TransportClient; 2] = [&http1_client, &ctx_client];
    for (index, client) in clients.iter().enumerate() {
        for (status, action, body, limit) in [
            ("202 Accepted", "challenge", "short", 4096),
            ("405 Method Not Allowed", "captcha", "body over the cap", 1),
        ] {
            let path = format!("/challenge-{index}-{action}");
            let response = format!(
                "HTTP/1.1 {status}\r\nX-Amzn-Waf-Action: {action}\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{body}"
            );
            origin
                .first_replies
                .lock()
                .unwrap()
                .insert(path.clone(), response.into_bytes());
            let error = match client
                .get_with_options(&origin.url(&path), client.default_timeout(), limit, false)
                .await
            {
                Ok(_) => panic!("expected a challenge from {}", client.transport_name()),
                Err(error) => error,
            };
            assert_eq!(
                transport_error_kind(&error),
                Some(TransportErrorKind::ChallengeBlocked)
            );
        }
    }
    assert_eq!(origin.requests.lock().unwrap().len(), 4);
}

#[cfg(feature = "cronet")]
#[tokio::test]
async fn localhost_cronet_native_callbacks_preserve_typed_capture_refusals() {
    use pleb::transport::{transport_error_kind, RequestHeaderOptions, TransportErrorKind};

    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let client = context.client().unwrap();
    assert_eq!(client.transport_name(), "cronet");
    let origin = Origin::start().await;
    for (path, reply, message) in [
        (
            "/redirect",
            "HTTP/1.1 302 Found\r\nLocation: /clean?token=redirect_secret\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "public capture refused (no_store): response forbids storage (no-store)",
        ),
        (
            "/response",
            "HTTP/1.1 200 OK\r\nSet-Cookie: secret_session=secret_cookie_value\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nshort",
            "public capture refused (set_cookie): response set a cookie",
        ),
        (
            "/short-503",
            "HTTP/1.1 503 Service Unavailable\r\nCache-Control: private\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nshort",
            "public capture refused (private): response is marked private",
        ),
    ] {
        origin
            .first_replies
            .lock()
            .unwrap()
            .insert(path.into(), reply.as_bytes().to_vec());
        let error = client
            .get_with_request_options(
                &origin.url(path),
                context.config.timeout,
                4096,
                &RequestHeaderOptions {
                    require_public_capture_headers: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&error),
            Some(TransportErrorKind::PublicCaptureDisallowed)
        );
        assert_refusal(error.to_string(), message);
    }
    let requests = origin.requests.lock().unwrap();
    let paths: Vec<_> = requests.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["/redirect", "/response", "/short-503"]);
}

#[test]
fn offline_evidence_read_reports_invalid_citation_in_json() {
    let state = TempStateDir::new();
    let invalid = error(
        evidence(
            state.path(),
            &["read", "cite:audit/ev_0123456789abcdef#doc@2..1"],
        ),
        6,
        "invalid_citation",
    );
    let hint = string(&invalid, "hint");
    for part in [
        "cite:<collection>/<snapshot_id>#<locator>[@start..end]",
        "evidence list",
        "evidence outline",
    ] {
        assert!(hint.contains(part), "{hint}");
    }
    let url = "https://user:secret@example.org/path?token=private#fragment";
    let invalid = error(
        evidence(state.path(), &["read", url]),
        6,
        "invalid_citation",
    );
    for secret in ["user:", "secret", "token=", "private", "fragment"] {
        assert!(!invalid.to_string().contains(secret), "{invalid}");
    }
}

#[test]
fn offline_evidence_diff_reports_invalid_citation_for_either_operand() {
    let state = TempStateDir::new();
    let invalid = "cite:audit/ev_0123456789abcdef#doc@2..1";
    let valid = "cite:audit/ev_0123456789abcdef#doc";
    for (left, right) in [(invalid, valid), (valid, invalid)] {
        error(
            evidence(state.path(), &["diff", left, right]),
            6,
            "invalid_citation",
        );
    }
}

#[test]
fn offline_import_indexes_markdown_after_a_leading_html_banner() {
    let state = TempStateDir::new();
    let (_, markdown) = include_str!("corpus/ratchet_markdown_html_banner.html")
        .split_once('\n')
        .unwrap();
    let path = write_input(state.path(), "README.md", markdown.as_bytes());
    let imported = success(import_file(
        state.path(),
        "audit",
        &path,
        &["--content-type", "text/markdown"],
    ));
    assert_eq!(imported["content_type"], "text/markdown");
    let search = success(evidence(state.path(), &["search", "audit", "Features"]));
    assert_eq!(search["total_matches"], 1);
    let hit = &search["matches"][0];
    assert_eq!(hit["heading"], "Features");
    assert!(string(hit, "citation").ends_with("#sec:1"));
    let section = success(evidence(state.path(), &["read", string(hit, "citation")]));
    assert_eq!(
        string(&section, "content").trim_end(),
        markdown[markdown.find("## Features").unwrap()..].trim_end()
    );
}

#[test]
fn offline_import_rejects_html_shells_declared_as_markdown() {
    let state = TempStateDir::new();
    let utf16: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(
            std::str::from_utf8(SHELL)
                .unwrap()
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        )
        .collect();
    for (name, bytes) in [("commented.md", SHELL), ("utf16.md", utf16.as_slice())] {
        let path = write_input(state.path(), name, bytes);
        error(
            import_file(
                state.path(),
                "audit",
                &path,
                &["--content-type", "text/markdown"],
            ),
            1,
            "incomplete_document",
        );
    }
    assert!(!state.path().join("evidence").exists());
}

#[test]
fn offline_import_rejects_directory_suffixes_on_regular_files() {
    let state = TempStateDir::new();
    let path = write_input(state.path(), "manual.md", b"# Manual\n\nImported text.");
    for suffix in ["/", "/."] {
        let input = format!("{}{suffix}", path.display());
        error(
            import_file(state.path(), "audit", Path::new(&input), &[]),
            6,
            "invalid_input",
        );
    }
    assert!(!state.path().join("evidence").exists());
}

#[test]
fn offline_import_refuses_symlinked_parent_and_late_binary_bytes() {
    use std::os::unix::fs::symlink;

    let state = TempStateDir::new();
    let real = state.path().canonicalize().unwrap();
    let path = write_input(&real, "manual.md", b"# Manual\n\nImported text.");
    let parent_alias = real.join("alias");
    symlink(&real, &parent_alias).unwrap();
    error(
        command(state.path())
            .args(["evidence", "import", "audit"])
            .arg(parent_alias.join(path.file_name().unwrap()))
            .output()
            .unwrap(),
        6,
        "invalid_input",
    );

    let mut late_binary = vec![b'a'; 9000];
    late_binary.push(0);
    let path = write_input(&real, "binary.md", &late_binary);
    error(
        import_file(state.path(), "audit", &path, &[]),
        5,
        "unsupported_content_type",
    );
    assert!(!state.path().join("evidence").exists());
}

#[tokio::test]
async fn localhost_fresh_capture_validates_privacy_and_budget_before_writing() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let origin = Origin::start().await;
    origin.serve(
        "/guide",
        Response::html(
            HTML,
            "Cache-Control: public, max-age=3600\r\nETag: \"v1\"\r\n",
        ),
    );
    let url = origin.url("/guide");
    let context = RuntimeContext::new(real_runtime(state)).unwrap();
    warm_cache(&context, &url).await;
    let collection = "audit".parse().unwrap();
    for (headers, message) in [
        (
            "Cache-Control: private\r\n",
            "public capture refused (private): response is marked private",
        ),
        (
            "Set-Cookie: secret_session=secret_cookie_value\r\n",
            "public capture refused (set_cookie): response set a cookie",
        ),
        (
            "Cache-Control: no-store\r\n",
            "public capture refused (no_store): response forbids storage (no-store)",
        ),
        (
            "Vary: X-Secret-Header\r\n",
            "public capture refused (unsupported_vary): response varies on unsupported request headers",
        ),
        (
            "Cache-Control: max-age=secret_value\r\n",
            "public capture refused (invalid_cache_control): response had malformed or conflicting Cache-Control directives",
        ),
        (
            "Age: secret_value\r\n",
            "public capture refused (incomplete_headers): response lacked complete anonymous public cache headers",
        ),
    ] {
        origin.serve("/guide", Response::html(HTML, headers));
        let count = origin.requests.lock().unwrap().len();
        let result =
            capture_public_snapshot(&context, &collection, &url, None, None, McpAccess::None)
                .await
                .unwrap_err();
        assert_eq!(result.kind(), "invalid_input", "{result}");
        assert_eq!(result.exit_code(), 6);
        assert_refusal(result.to_string(), message);
        assert!(!state.join("evidence").exists());
        let requests = origin.requests.lock().unwrap();
        assert!(requests[count..].iter().any(|(path, _)| path == "/guide"));
        for (_, request) in &requests[count..] {
            let request = request.to_ascii_lowercase();
            assert!(!request.contains("\r\nif-none-match:") && !request.contains("\r\ncookie:"));
        }
    }
    assert_eq!(page_cache_stats(state).entries, 1);
    origin.serve("/image.pdf", Response::pdf(build_minimal_text_pdf(&[""])));
    let result = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/image.pdf"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(result.kind(), "incomplete_document");
    assert!(!state.join("evidence").exists());
    origin.serve(
        "/shell",
        Response::html(std::str::from_utf8(SHELL).unwrap(), ""),
    );
    let result = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/shell"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(result.kind(), "incomplete_document");
    assert!(!state.join("evidence").exists());
    let result = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/blocked"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(result.kind(), "robots_disallowed");
    assert_eq!(result.exit_code(), 2);
    assert!(!state.join("evidence").exists());

    success(evidence(state, &["init", "audit", "--max-bytes", "16384"]));
    let before = files(&state.join("evidence"));
    let count = origin.requests.lock().unwrap().len();
    let result = capture_public_snapshot(
        &context,
        &collection,
        &url,
        None,
        Some(256),
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(result.kind(), "invalid_input");
    assert_eq!(origin.requests.lock().unwrap().len(), count);
    assert_eq!(files(&state.join("evidence")), before);
    origin.serve("/guide", Response::html(HTML, ""));
    let wrong = "0".repeat(64).parse().unwrap();
    let failure = capture_public_snapshot(
        &context,
        &collection,
        &url,
        Some(wrong),
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(failure.kind(), "digest_mismatch");
    assert_eq!(files(&state.join("evidence")), before);
}

#[tokio::test]
async fn localhost_unsigned_capture_across_redirect_and_markdown_mirror() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let origin = Origin::start().await;
    configure_environment();
    init_web_bot_auth(
        state,
        "https://agent.example.org/",
        CredentialStorage::File,
        false,
    )
    .unwrap();
    let context = RuntimeContext::new(real_runtime(state)).unwrap();
    assert!(context
        .resolve_web_bot_auth_signer_for_url(&"https://example.org/".parse().unwrap())
        .await
        .unwrap()
        .is_some());
    origin.serve(
        "/start",
        Response {
            status: "302 Found",
            content_type: "text/plain",
            headers: "Location: /guide\r\n",
            body: Vec::new(),
        },
    );
    origin.serve(
        "/guide",
        Response::html(
            HTML,
            "Link: </guide.md>; rel=\"alternate\"; type=\"text/markdown\"\r\n",
        ),
    );
    let markdown = b"# Archival Mirror\n\nThe signed runtime sends anonymous requests to this Markdown mirror.\n";
    origin.serve(
        "/guide.md",
        Response {
            status: "200 OK",
            content_type: "text/markdown",
            headers: "Vary: Accept\r\n",
            body: markdown.to_vec(),
        },
    );
    let receipt = capture_public_snapshot(
        &context,
        &"signed".parse().unwrap(),
        &origin.url("/start"),
        None,
        None,
        McpAccess::ReadWrite,
    )
    .await
    .unwrap();
    assert_eq!(receipt.provenance.strategy, "markdown_mirror");
    assert_eq!(
        receipt.provenance.final_url.as_deref(),
        Some(origin.url("/guide").as_str())
    );
    assert_eq!(
        receipt.provenance.representation_url.as_deref(),
        Some(origin.url("/guide.md").as_str())
    );
    assert_eq!(receipt.provenance.acquired_sha256, sha256_hex(markdown));
    let requests = origin.requests.lock().unwrap();
    for path in ["/start", "/guide", "/guide.md"] {
        assert!(
            requests.iter().any(|(request, _)| request == path),
            "{requests:?}"
        );
    }
    for (_, request) in requests.iter() {
        for header in [
            "signature",
            "signature-input",
            "signature-agent",
            "cookie",
            "authorization",
        ] {
            assert!(!request
                .to_ascii_lowercase()
                .contains(&format!("\r\n{header}:")));
        }
    }
    assert_eq!(
        success(evidence(state, &["list", "signed"]))["mcp_access"],
        "read_write"
    );
}

#[tokio::test]
async fn capture_rejects_proxy_and_private_cli_inputs() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let collection = "audit".parse().unwrap();
    let mut context = RuntimeContext::new(real_runtime(state)).unwrap();
    context.config.proxy = pleb::transport::ProxyPolicy::Explicit("socks5://127.0.0.1:9".into());
    let result = capture_public_snapshot(
        &context,
        &collection,
        "https://example.org/",
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(result.kind(), "invalid_input");
    assert!(result.to_string().contains("proxy"));

    for args in [
        vec!["capture", "audit", "http://127.0.0.1:9/"],
        vec![
            "capture",
            "audit",
            "https://example.org/",
            "--storage-state",
            "secret.json",
        ],
        vec![
            "capture",
            "audit",
            "https://example.org/",
            "--proxy",
            "socks5://127.0.0.1:9",
        ],
        vec!["capture", "audit", "https://user:password@example.org/"],
    ] {
        error(evidence(state, &args), 6, "invalid_input");
    }
    assert!(!state.join("evidence").exists());
}

#[test]
fn offline_import_recovers_orphans_only_after_verifying_membership() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let input = write_input(
        state,
        "source.txt",
        b"Evidence that survived an orphaned transaction.",
    );
    let first = success(import_file(state, "audit", &input, &[]));
    let snapshots = state.join("evidence/audit/snapshots");
    let orphan = write_input(&snapshots, ".tmp-abandoned", b"unfinished transaction");
    let blob = state
        .join("evidence/audit/blobs")
        .join(format!("{}.blob", string(&first, "acquired_sha256")));
    let original = fs::read(&blob).unwrap();
    fs::write(&blob, b"Corrupted bytes").unwrap();
    error(
        import_file(state, "audit", &input, &[]),
        8,
        "integrity_mismatch",
    );
    assert!(orphan.is_file());
    fs::write(&blob, original).unwrap();
    success(import_file(state, "audit", &input, &[]));
    assert!(!orphan.exists());
    success(evidence(
        state,
        &["read", string(&first, "citation"), "--verify-blob"],
    ));
}

#[tokio::test]
async fn localhost_capture_diff_aligns_two_versions_after_origin_shutdown() {
    let directory = TempStateDir::new();
    let state = directory.path();
    let context = RuntimeContext::new(real_runtime(state)).unwrap();
    let origin = Origin::start().await;
    let url = origin.url("/guide");
    let collection = "audit".parse().unwrap();
    origin.serve("/guide", Response::html(HTML, ""));
    let left = capture_public_snapshot(&context, &collection, &url, None, None, McpAccess::None)
        .await
        .unwrap();
    let changed = HTML.replace(
        "<h2>Architecture</h2>",
        "<h2>Installation</h2><p>The package includes the prerequisites and setup steps for installation.</p><h2>Architecture</h2>",
    ).replace("latency and verification details.", "latency and revised operating guidance.");
    origin.serve("/guide", Response::html(&changed, ""));
    let right = capture_public_snapshot(&context, &collection, &url, None, None, McpAccess::None)
        .await
        .unwrap();
    drop(origin);
    let left_unit = left
        .units
        .iter()
        .find(|unit| unit.heading == "Architecture")
        .unwrap();
    let right_unit = right
        .units
        .iter()
        .find(|unit| unit.heading == "Architecture")
        .unwrap();
    assert_ne!(left_unit.locator, right_unit.locator);
    let left_slice = format!("{}@0..30", left_unit.citation);
    let right_slice = format!("{}@0..30", right_unit.citation);
    let literal = success(evidence(
        state,
        &["diff", &left_slice, &right_slice, "--reextract"],
    ));
    assert_eq!(literal["source_bytes_changed"], true);
    assert_eq!(literal["projected_text_changed"], true);
    assert_eq!(literal["passage_changed"], false);
    let left_reference = format!("audit/{}", left.snapshot_id);
    let right_reference = format!("audit/{}", right.snapshot_id);
    let pair = success(evidence(
        state,
        &["diff", &left_reference, &right_reference],
    ));
    assert_eq!(pair["added_units"][0]["heading"], "Installation");
    assert_eq!(
        pair["changed_units"][0]["left"]["citation"],
        left_unit.citation
    );
    assert_eq!(
        pair["changed_units"][0]["right"]["citation"],
        right_unit.citation
    );
    let latest = success(evidence(
        state,
        &["diff", "--collection", "audit", "--url", &url],
    ));
    assert_eq!(
        latest["changed_units"][0]["left"]["heading"],
        "Architecture"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn localhost_mcp_capture_rechecks_collection_authority_at_commit() {
    use pleb::evidence::ops::{self, DeleteTarget};

    let directory = TempStateDir::new();
    let state = directory.path();
    let context = Arc::new(RuntimeContext::new(real_runtime(state)).unwrap());
    let origin = Origin::start().await;
    origin.serve("/guide", Response::html(HTML, ""));
    let collection = "audit".parse().unwrap();
    ops::init_collection(state, &collection, 1_000_000, 4, McpAccess::ReadWrite).unwrap();

    let (requested, resume) = origin.pause_reply("/guide");
    let mut mcp = McpTestClient::spawn_io(context);
    mcp.initialize(1, "2025-06-18").await;
    let url = origin.url("/guide");
    let capture = tokio::spawn(async move {
        let reply = mcp
            .send(&mcp_tool_call(
                2,
                "pleb_evidence",
                json!({
                    "action": "capture", "collection": "audit", "url": url,
                }),
            ))
            .await;
        mcp.shutdown().await.unwrap();
        reply
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), requested)
        .await
        .unwrap()
        .unwrap();
    ops::delete_evidence(state, &collection, DeleteTarget::All).unwrap();
    ops::init_collection(state, &collection, 1_000_000, 4, McpAccess::None).unwrap();
    let before = files(&state.join("evidence"));
    resume.send(()).unwrap();

    let result = &capture.await.unwrap()["result"];
    assert_eq!(result["isError"], true, "{result}");
    let payload = &result["structuredContent"];
    assert_eq!(payload["kind"], "evidence_access_denied");
    assert!(payload.get("exit_code").is_none());
    let text = result["content"][0]["text"].as_str().unwrap();
    for key in ["kind", "error", "hint"] {
        let value = payload[key].as_str().unwrap();
        assert!(!value.is_empty() && text.contains(value), "{key}");
    }
    assert!(!text.starts_with('{'));
    assert_eq!(files(&state.join("evidence")), before);
}

#[tokio::test]
async fn localhost_capture_redacts_redirect_secrets_headers_and_meta_refresh_credentials() {
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let origin = Origin::start().await;
    let collection: pleb::evidence::CollectionName = "audit".parse().unwrap();

    origin.serve(
        "/robots.txt",
        Response {
            status: "200 OK",
            content_type: "text/plain",
            headers: "",
            body: b"User-agent: *\nDisallow: /download/\n".to_vec(),
        },
    );
    origin.serve(
        "/signed-denied",
        Response {
            status: "302 Found",
            content_type: "text/plain",
            headers:
                "Location: /download/SECRET?token=SIGNED\r\nCache-Control: public, max-age=60\r\n",
            body: Vec::new(),
        },
    );
    let denied = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/signed-denied"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(denied.kind(), "robots_disallowed");
    let msg = denied.to_string();
    assert!(
        msg.contains(&origin.base)
            && !msg.contains("/download")
            && !msg.contains("SECRET")
            && !msg.contains("SIGNED"),
        "{msg}"
    );

    // 1. Clean redirect to a signed URL that challenges on 403 must redact query/path
    //    while preserving origin, HTTP status, typed challenge kind, and exit code 2.
    origin.serve(
        "/signed-start",
        Response {
            status: "302 Found",
            content_type: "text/plain",
            headers: "Location: /secret-challenge?sig=TOP_SECRET_SIG_999\r\nCache-Control: public, max-age=60\r\n",
            body: Vec::new(),
        },
    );
    origin.serve(
        "/secret-challenge?sig=TOP_SECRET_SIG_999",
        Response {
            status: "403 Forbidden",
            content_type: "text/html",
            headers: "CF-Mitigated: challenge\r\nCache-Control: public, max-age=60\r\n",
            body: b"<html><body>Just a moment...</body></html>".to_vec(),
        },
    );
    let challenge_err = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/signed-start"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(challenge_err.kind(), "challenge");
    assert_eq!(challenge_err.exit_code(), 2);
    let challenge_msg = challenge_err.to_string();
    assert!(challenge_msg.contains(&origin.base), "{challenge_msg}");
    assert!(
        !challenge_msg.contains("TOP_SECRET_SIG_999"),
        "{challenge_msg}"
    );
    assert!(
        !challenge_msg.contains("/secret-challenge"),
        "{challenge_msg}"
    );

    // 2. Blocked response carrying WWW-Authenticate header must redact raw header values
    //    while preserving blocked kind, status, origin, and exit code 2.
    origin.serve(
        "/forbidden-auth",
        Response {
            status: "403 Forbidden",
            content_type: "text/plain",
            headers: "WWW-Authenticate: Bearer realm=\"SECRET_REALM_888\"\r\nServer: SecretEdge/9\r\nCache-Control: public, max-age=60\r\n",
            body: b"Forbidden".to_vec(),
        },
    );
    let blocked_err = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/forbidden-auth"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(blocked_err.kind(), "blocked");
    assert_eq!(blocked_err.exit_code(), 2);
    let blocked_msg = blocked_err.to_string();
    assert!(blocked_msg.contains(&origin.base), "{blocked_msg}");
    assert!(!blocked_msg.contains("SECRET_REALM_888"), "{blocked_msg}");
    assert!(!blocked_msg.contains("SecretEdge"), "{blocked_msg}");

    // 3. Meta-refresh carrying userinfo credentials must never echo password or query.
    let credentialed_refresh = format!(
        "{}/priv?tok=SECRET_TOK_777",
        origin
            .base
            .replacen("http://", "http://alice:SECRET_PASS_777@", 1)
    );
    origin.serve(
        "/meta-secret",
        Response::html(
            &format!(
                r#"<!doctype html><html><head><meta http-equiv="refresh" content="0;url={credentialed_refresh}"></head><body>Redirecting</body></html>"#
            ),
            "Cache-Control: public, max-age=60\r\n",
        ),
    );
    let meta_err = capture_public_snapshot(
        &context,
        &collection,
        &origin.url("/meta-secret"),
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap_err();
    assert_eq!(meta_err.kind(), "invalid_url", "{meta_err}");
    let meta_msg = meta_err.to_string();
    assert!(!meta_msg.contains("SECRET_PASS_777"), "{meta_msg}");
    assert!(!meta_msg.contains("SECRET_TOK_777"), "{meta_msg}");
    assert!(origin
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|(path, _)| !path.starts_with("/priv")));
    assert!(!state.path().join("evidence").exists());
}

#[tokio::test]
async fn strict_public_capture_rejects_incompatible_daemon_and_signed_transport_apis() {
    use pleb::auth::SecretString;
    use pleb::transport::web_bot_auth::{execute_signed_get, WebBotAuthSigner};
    use pleb::transport::{
        transport_error_kind, RequestHeaderOptions, TransportClient, TransportErrorKind,
    };

    let state = TempStateDir::new();
    let origin = Origin::start().await;
    origin.serve(
        "/ok",
        Response::html(HTML, "Cache-Control: public, max-age=60\r\n"),
    );
    let strict_opts = RequestHeaderOptions {
        require_public_capture_headers: true,
        ..Default::default()
    };

    // Daemon transport omits strict capture checks from v6 wire and must fail closed before IPC.
    let daemon_client = pleb::daemon::DaemonClient::new(
        state.path().to_path_buf(),
        None,
        std::time::Duration::from_secs(30),
        false,
    )
    .with_daemon_executable(Some(state.path().join("must-not-spawn-daemon")))
    .into_transport_client(std::time::Duration::from_secs(5));
    let daemon_err = daemon_client
        .get_with_request_options(
            &origin.url("/ok"),
            std::time::Duration::from_secs(5),
            4096,
            &strict_opts,
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&daemon_err),
        Some(TransportErrorKind::PublicCaptureDisallowed)
    );
    assert!(
        daemon_err.to_string().contains("incomplete_headers"),
        "{daemon_err}"
    );

    // Signed Web Bot Auth helper must fail closed before signing or network I/O.
    let jwk = r#"{"crv":"Ed25519","d":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A","kty":"OKP","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#;
    let signer = WebBotAuthSigner::from_credentials(
        &SecretString::new(jwk),
        &SecretString::new("https://web-bot-auth.example.workers.dev"),
    )
    .unwrap();
    let direct_client =
        TransportClient::new_anonymous_cookieless(None, std::time::Duration::from_secs(5)).unwrap();
    let signed_err = execute_signed_get(
        &direct_client,
        &origin.url("/ok"),
        std::time::Duration::from_secs(5),
        4096,
        &strict_opts,
        Some(&signer),
    )
    .await
    .unwrap_err();
    assert_eq!(
        transport_error_kind(&signed_err),
        Some(TransportErrorKind::PublicCaptureDisallowed)
    );
    assert!(
        signed_err.to_string().contains("authenticated_request"),
        "{signed_err}"
    );
    assert!(
        origin.requests.lock().unwrap().is_empty(),
        "incompatible strict transport requests must make zero network calls"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn evidence_capture_runs_with_live_daemon_and_skips_cronet_data_dir() {
    use pleb::daemon::{daemon_ping, daemon_stop, run_daemon};
    use std::time::Duration;

    let directory = TempStateDir::new();
    let state = directory.path();
    let state_clone = state.to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(state_clone, Duration::from_secs(30), false).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if daemon_ping(state).await.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon did not become ready in time"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    success(evidence(state, &["init", "demo"]));
    // Capture must not trip over the live daemon's state_dir lock and must reach URL validation.
    error(
        evidence(state, &["capture", "demo", "http://127.0.0.1:9/"]),
        6,
        "invalid_input",
    );
    assert!(
        !state.join("data").exists(),
        "evidence capture must not initialize a direct Cronet data directory"
    );

    assert!(daemon_stop(state).await.unwrap());
    tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn offline_outline_continues_plain_preview_and_aligns_versioned_roots() {
    let state = TempStateDir::new();
    let path = state.path();
    let sections = (0..60)
        .map(|i| format!("## Topic {i}\n\nBody {i}.\n\n"))
        .collect::<String>();
    let input = write_input(
        path,
        "manual.md",
        format!("# Python 3.12\n\nNotes.\n\n{sections}").as_bytes(),
    );
    let output = plain_command(path)
        .args(["evidence", "import", "audit"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(output.status.success());
    let preview = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        preview
            .lines()
            .filter(|line| line.starts_with("- "))
            .count(),
        50
    );
    assert!(preview.contains("Python 3.12 › Topic 0"));
    assert!(preview.contains("11 more units (run pleb evidence outline audit/"));
    let reference = preview
        .split("pleb evidence outline ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let page = success(evidence(
        path,
        &["outline", reference, "--offset", "50", "--limit", "2"],
    ));
    assert_eq!(page["units"].as_array().unwrap().len(), 2);
    assert_eq!(page["units"][0]["locator"], "sec:50");
    let updated = write_input(
        path,
        "updated.md",
        format!("# Python 3.13\n\nNotes.\n\n{sections}").as_bytes(),
    );
    let next = success(import_file(path, "audit", &updated, &[]));
    let diff = success(evidence(
        path,
        &[
            "diff",
            reference,
            &format!("audit/{}", string(&next, "snapshot_id")),
        ],
    ));
    assert_eq!(diff["changed_units"][0]["left"]["locator"], "sec:0");
    assert!(
        string(&diff["changed_units"][0], "line_diff").contains("-# Python 3.12\n+# Python 3.13")
    );
}

#[test]
fn offline_diff_shares_hunks_and_preserves_uncomputed_units() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let save = |number, word: &str| {
        let body = (0..100)
            .map(|i| {
                format!(
                    "## Unit {i}\n\n{}\n\n",
                    word.repeat(if i == 0 { 1000 } else { 30 })
                )
            })
            .collect::<String>();
        let text = format!("# Issue {number}\n\n{word}\n\n{body}");
        let path = write_input(state, &format!("{number}.md"), text.as_bytes());
        let receipt = success(import_file(state, "audit", &path, &[]));
        format!("audit/{}", string(&receipt, "snapshot_id"))
    };
    let left = save(123, "alpha");
    let right = save(987, "beta");
    let result = success(evidence(
        state,
        &["diff", &left, &right, "--max-bytes", "256"],
    ));
    let units = result["changed_units"].as_array().unwrap();
    assert_eq!(units.len(), 100);
    for unit in &units[..2] {
        assert!(string(unit, "line_diff").starts_with("@@ "));
    }
    assert!(
        units
            .iter()
            .map(|u| string(u, "line_diff").len())
            .sum::<usize>()
            <= 256
    );
    let recommended = units
        .iter()
        .map(|u| u["line_diff_window_bytes"].as_u64().unwrap())
        .sum::<u64>();
    let full = success(evidence(
        state,
        &[
            "diff",
            &left,
            &right,
            "--max-bytes",
            &recommended.to_string(),
        ],
    ));
    assert_eq!(result["truncated"], true);
    assert_eq!(result["recommended_max_bytes"], recommended);
    assert_eq!(full["truncated"], false);
    assert!(full["recommended_max_bytes"].is_null());
    let plain = plain_command(state)
        .args(["evidence", "diff", &left, &right, "--max-bytes", "256"])
        .output()
        .unwrap();
    let text = String::from_utf8(plain.stdout).unwrap();
    assert_eq!(text.matches("pass --max-bytes").count(), 1);
    assert!(text.contains("Changed 100 / Added 1 / Removed 1 / Unchanged 0 / Truncated"));
    assert!(full["changed_units"]
        .as_array()
        .unwrap()
        .iter()
        .all(|u| u["line_diff_truncated"] == false));
    assert_eq!(units[99]["line_diff_skipped"], "output_bytes");
    assert_eq!(units[99]["line_diff_truncated"], true);
    assert!(units[99]["line_diff_total_bytes"].is_null());
    assert_eq!(result["removed_units"][0]["heading"], "Issue 123");
    assert_eq!(result["added_units"][0]["heading"], "Issue 987");

    let bad = error(evidence(state, &["outline", "bad"]), 6, "invalid_input");
    assert!(string(&bad, "error").contains("outline expects collection/snapshot_id"));
    assert!(!string(&bad, "error").contains("diff operand"));
}

#[test]
fn offline_heading_only_roots_need_corroboration() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let save = |title: &str, body: &str| {
        let input = write_input(
            state,
            "manual.md",
            format!("# {title}\n\n## Overview\n\n{body}\n").as_bytes(),
        );
        let result = success(import_file(state, "audit", &input, &[]));
        format!("audit/{}", string(&result, "snapshot_id"))
    };
    let body = "Object-oriented filesystem paths for applications.";
    for (a, b) in [
        ("ACME-1.2.3", "ACME-1.2.4"),
        ("ACME-123", "ACME-456"),
        ("Ticket 1", "Ticket 2"),
        ("Customer 123", "Customer 456"),
        ("ACME-123 3.12.16", "ACME-456 3.13.18"),
        ("Customer 3.12.16", "Customer 3.13.18"),
    ] {
        let record = |name: &str| {
            let path = write_input(
                state,
                "record.md",
                format!("# {name}\n\n## Status\n\nOpen\n").as_bytes(),
            );
            let result = success(import_file(state, "audit", &path, &[]));
            format!("audit/{}", string(&result, "snapshot_id"))
        };
        let diff = success(evidence(state, &["diff", &record(a), &record(b)]));
        assert_eq!(diff["removed_units"][0]["locator"], "sec:0", "{diff}");
        assert_eq!(diff["added_units"][0]["locator"], "sec:0", "{diff}");
    }
    for (family, other_body, aligned) in [
        ("Python pathlib", body, true),
        ("Python pathlib", "Other material.", false),
        ("Support Ticket", body, false),
        ("Record", body, false),
    ] {
        let left = save(&format!("{family} 3.12"), body);
        let right = save(&format!("{family} 3.13"), other_body);
        let diff = success(evidence(state, &["diff", &left, &right]));
        assert_eq!(
            diff["changed_units"][0]["left"]["locator"] == "sec:0",
            aligned,
            "{diff}"
        );
        if !aligned {
            assert_eq!(diff["removed_units"][0]["locator"], "sec:0");
        }
    }
    let list = plain_command(state)
        .args(["evidence", "list", "audit"])
        .output()
        .unwrap();
    let text = String::from_utf8(list.stdout).unwrap();
    assert!(
        text.contains("Python pathlib 3.12")
            && text.contains("2 units")
            && text.contains("local import"),
        "{text}"
    );
}

#[test]
fn offline_list_reads_new_summaries_and_isolates_damaged_legacy_records() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let save = |title: &str| {
        let path = write_input(state, "one.md", format!("# {title}\n\nBody\n").as_bytes());
        success(import_file(state, "audit", &path, &[]))["snapshot_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let damaged = save("Damaged");
    let good = save("Healthy");
    let root = state.join("evidence/audit");
    let path = root.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    fs::write(root.join(format!("snapshots/{damaged}.json")), b"bad").unwrap();
    let list = || success(evidence(state, &["list", "audit"]));
    assert_eq!(list()["snapshots"].as_array().unwrap().len(), 2);
    manifest["snapshots"][&good]["title"] = json!("One\nTwo\u{1b}Three");
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let plain = plain_command(state)
        .args(["evidence", "list", "audit"])
        .output()
        .unwrap();
    let text = String::from_utf8(plain.stdout).unwrap();
    assert!(
        text.lines()
            .any(|line| line.ends_with("One Two Three · 1 unit · local import")),
        "{text}"
    );
    for entry in manifest["snapshots"].as_object_mut().unwrap().values_mut() {
        for key in ["title", "unit_count", "origin_kind"] {
            entry.as_object_mut().unwrap().remove(key);
        }
    }
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = list();
    assert_eq!(output["snapshots"].as_array().unwrap().len(), 1);
    assert_eq!(output["snapshots"][0]["snapshot_id"], good);
    assert_eq!(output["snapshots"][0]["title"], "Healthy");
    assert_eq!(output["snapshots"][0]["unit_count"], 1);
}

#[test]
fn offline_html_import_lists_clean_document_titles() {
    let dir = TempStateDir::new();
    let state = dir.path();
    for (html, expected) in [
        (
            "<title>RFC\n8288&#27;Web Linking</title><pre>Specification</pre>",
            Some("RFC 8288 Web Linking"),
        ),
        (
            "<body><title>Fragment &amp; title</title><p>Body</p>",
            Some("Fragment & title"),
        ),
        (
            "<h1>Real heading</h1><title>Late title</title>",
            Some("Real heading"),
        ),
        (
            "<body><template><title>Fake</title></template><title>Real</title><p>Body</p>",
            Some("Real"),
        ),
        (
            "<body><h1>&#27;\u{200b}</h1><title>Valid</title><p>Body</p>",
            Some("Valid"),
        ),
        (
            "<body><h1>&#27;</h1><title>&#27;</title><title>Next</title><p>Body</p>",
            Some("Next"),
        ),
        (
            "<body><h1>\u{202e}</h1><title>Safe</title><p>Body</p>",
            Some("Safe"),
        ),
        ("<svg><title>Logo</title></svg><p>Body</p>", None),
    ] {
        let path = write_input(state, "rfc.html", html.as_bytes());
        let receipt = success(import_file(state, "audit", &path, &[]));
        assert_eq!(receipt["title"].as_str(), expected, "{receipt}");
    }
    let list = plain_command(state)
        .args(["evidence", "list", "audit"])
        .output()
        .unwrap();
    let text = String::from_utf8(list.stdout).unwrap();
    assert!(
        text.contains("RFC 8288 Web Linking") && !text.contains('\x1b'),
        "{text}"
    );
}

#[test]
fn offline_pathlib_heading_only_root_uses_later_aligned_prose() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let save = |version: &str, intro: &str, separator: &str| {
        let doc = format!(
            "# pathlib{separator}Object-oriented filesystem paths{separator}Python {version} documentation\n\n## Overview\n\n{}\n\n## Pure paths\n\nBuild a path without filesystem calls.\n\n## Concrete paths\n\nThese support real filesystem operations.\n",
            intro.repeat(600)
        );
        let path = write_input(state, "pathlib.md", doc.as_bytes());
        let receipt = success(import_file(state, "audit", &path, &[]));
        format!("audit/{}", string(&receipt, "snapshot_id"))
    };
    for (a, b, sep) in [("3.12.16", "3.13.18", " — "), ("3.12", "3.13", "—")] {
        let left = save(a, "Original introduction. ", sep);
        let right = save(b, "Revised opening. ", sep);
        let diff = success(evidence(state, &["diff", &left, &right]));
        assert_eq!(
            diff["changed_units"][0]["left"]["locator"], "sec:0",
            "{diff}"
        );
        assert_eq!(diff["changed_units"][0]["right"]["locator"], "sec:0");
    }
}

#[test]
fn offline_bad_citations_never_echo_input() {
    let state = TempStateDir::new();
    let valid = "cite:audit/ev_0123456789abcdef#doc";
    for bad in [
        "//user:secret@example.org/path?token=private",
        "cite:audit/ev_0123456789abcdef#https://user:secret@example.org/path?token=private",
        "cite:audit/ev_0123456789abcdef#example.org/path?token=private",
        "cite:audit/ev_0123456789abcdef#doc@example.org/path?token=private",
    ] {
        for args in [
            &["read", bad][..],
            &["diff", bad, valid],
            &["diff", valid, bad],
        ] {
            for output in [
                plain_command(state.path())
                    .arg("evidence")
                    .args(args)
                    .output()
                    .unwrap(),
                evidence(state.path(), args),
            ] {
                assert_eq!(output.status.code(), Some(6));
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if args[0] == "read" || bad.starts_with("cite:") {
                    if !output.stderr.is_empty() && text.starts_with("error:") {
                        assert!(text.contains("; hint:"), "{text}");
                    }
                    assert!(
                        text.contains("cite:<collection>/<snapshot_id>#<locator>[@start..end]"),
                        "{text}"
                    );
                }
                for secret in [
                    "user:",
                    "secret",
                    "example.org",
                    "/path",
                    "token=",
                    "private",
                ] {
                    assert!(!text.contains(secret), "{text}");
                }
            }
        }
    }
}

#[test]
fn offline_dual_h1_titles_require_an_aligned_body_root() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let save = |title: &str, root: &str, intro: &str| {
        let input = write_input(
            state,
            "dual.md",
            format!("# {title}\n\n# {root}\n\n{intro}\n\n## Status\n\nOpen\n").as_bytes(),
        );
        let result = success(import_file(state, "audit", &input, &[]));
        format!("audit/{}", string(&result, "snapshot_id"))
    };
    for root in [
        "pathlib — Object-oriented filesystem paths",
        "dataclasses — Data Classes",
    ] {
        let title = |version: &str| format!("{root} — Python {version} documentation");
        let left = save(
            &title("3.12.16"),
            root,
            "This module provides useful tools for Python programs.",
        );
        for (right_root, aligned) in [(root, true), ("Other module", false)] {
            let right = save(
                &title("3.13.18"),
                right_root,
                "This module provides useful tools for Python applications.",
            );
            let diff = success(evidence(state, &["diff", &left, &right]));
            if aligned {
                for i in 0..2 {
                    for side in ["left", "right"] {
                        let unit = &diff["changed_units"][i][side];
                        assert_eq!(unit["locator"], format!("sec:{i}"), "{diff}");
                        assert_eq!(unit["heading_path"].as_array().unwrap().len(), 1);
                    }
                }
            } else {
                assert_eq!(diff["removed_units"][0]["locator"], "sec:0", "{diff}");
            }
        }
    }
    let ticket = |id: &str| {
        let input = write_input(
            state,
            "dual.md",
            format!("# ACME-{id}\n\n# Status\n\nThis ticket is currently open.").as_bytes(),
        );
        let result = success(import_file(state, "audit", &input, &[]));
        format!("audit/{}", string(&result, "snapshot_id"))
    };
    let diff = success(evidence(
        state,
        &["diff", &ticket("1.2.3"), &ticket("1.2.4")],
    ));
    for side in ["removed_units", "added_units"] {
        assert_eq!(diff[side][0]["locator"], "sec:0", "{diff}");
    }
    for (a, b) in [
        ("ACME-123", "ACME-456"),
        ("ACME-1.2.3", "ACME-1.2.4"),
        ("Ticket 1", "Ticket 2"),
    ] {
        let diff = success(evidence(
            state,
            &["diff", &save(a, "Record", ""), &save(b, "Record", "")],
        ));
        assert_eq!(diff["removed_units"][0]["locator"], "sec:0", "{diff}");
        assert_eq!(diff["added_units"][0]["locator"], "sec:0", "{diff}");
    }
}

#[test]
fn offline_untitled_pre_import_has_no_empty_labels() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let save = |name: &str| {
        let path = write_input(
            state,
            "bare.html",
            format!("<pre>{name} Web Linking</pre>").as_bytes(),
        );
        let result = success(import_file(state, "audit", &path, &[]));
        format!("audit/{}", string(&result, "snapshot_id"))
    };
    let (a, b) = (save("RFC 5988"), save("RFC 8288"));
    for args in [vec!["outline", &a], vec!["diff", &a, &b]] {
        let out = plain_command(state)
            .arg("evidence")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success()
                && text.contains("#doc")
                && !text.contains("()")
                && !text.contains(" \n"),
            "{text}"
        );
    }
}

fn copy_fixture_private(src: &Path, dst: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(dst).unwrap();
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700)).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_fixture_private(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
            fs::set_permissions(&dst_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

#[test]
fn offline_extractor_version_is_decoupled_from_package_version() {
    let version = pleb::evidence::current_extractor_version();
    assert_eq!(
        version,
        format!("pleb-extract-e{}", pleb::evidence::EXTRACTOR_EPOCH)
    );
    assert!(
        !version.contains(env!("CARGO_PKG_VERSION")),
        "extractor version must not embed CARGO_PKG_VERSION: {version}"
    );
}

#[test]
fn offline_v0_10_0_frozen_fixture_replays_byte_identical_and_verifies() {
    let fixture_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/evidence_v0_10_0");
    let dir = TempStateDir::new();
    let state = dir.path();
    copy_fixture_private(&fixture_root, &state.join("evidence"));

    // Assert the frozen fixture preserves exact v0.10.0 on-disk schema markers.
    let manifest_text = fs::read_to_string(state.join("evidence/legacy/manifest.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
    assert_eq!(manifest["schema_version"], 1);
    let snap_id = manifest["snapshots"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    let record_text =
        fs::read_to_string(state.join(format!("evidence/legacy/snapshots/{snap_id}.json")))
            .unwrap();
    let record: Value = serde_json::from_str(&record_text).unwrap();
    assert!(
        record.get("schema_version").is_none(),
        "v0.10.0 snapshot fixture must omit per-record schema_version"
    );
    assert_eq!(record["strategy"], "reqwest");
    assert_eq!(record["extractor_version"], "0.10.0+e2");

    // Replay via list, outline, read --verify-blob, search, and verify.
    let listed = success(evidence(state, &["list", "legacy"]));
    assert_eq!(listed["snapshots"].as_array().unwrap().len(), 1);

    let outline = success(evidence(state, &["outline", &format!("legacy/{snap_id}")]));
    assert_eq!(outline["unit_count"], 2);

    let citation = format!("cite:legacy/{snap_id}#sec:1");
    let read = success(evidence(state, &["read", &citation, "--verify-blob"]));
    assert_eq!(read["integrity"]["record_verified"], true);
    assert_eq!(read["integrity"]["projection_verified"], true);
    assert_eq!(read["integrity"]["unit_verified"], true);
    assert_eq!(read["integrity"]["blob_verified"], true);
    assert_eq!(read["provenance"]["strategy"], "reqwest");
    assert_eq!(
        read["content"],
        "## Guarantees\n\nCitations replay byte-identically across upgrades."
    );

    let search = success(evidence(state, &["search", "legacy", "byte-identically"]));
    assert_eq!(search["match_outcome"], "matched");
    assert_eq!(search["matches"][0]["citation"], citation);

    let verified = success(evidence(state, &["verify", "legacy"]));
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["collections_checked"], 1);
    assert_eq!(verified["snapshots_verified"], 1);
    assert_eq!(verified["blobs_verified"], 1);
}

#[test]
fn offline_snapshots_store_dominant_collapsed_disclosures_and_leave_minor_ones_out() {
    let dir = TempStateDir::new();
    let state = dir.path();
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let stored = |id: &str, extension: &str| {
        fs::read_to_string(state.join(format!("evidence/panels/snapshots/{id}.{extension}")))
            .unwrap()
    };

    // Collapsed panels hold most of this page's text, so the snapshot keeps them.
    let dominant = success(import_file(
        state,
        "panels",
        &corpus.join("frontier_dominant_collapsed_disclosures.html"),
        &["--url", "https://parks.example.org/larkspur-ridge/passes"],
    ));
    let dominant_id = string(&dominant, "snapshot_id");
    let record: Value = serde_json::from_str(&stored(dominant_id, "json")).unwrap();
    assert_eq!(record["extract_options"]["reveal"], "auto");
    assert_eq!(
        record["extractor_version"],
        pleb::evidence::current_extractor_version()
    );
    let projection = stored(dominant_id, "md");
    assert!(projection.len() >= 1700, "{projection}");
    assert!(
        projection.contains("The annual pass costs 45 credits")
            && projection.contains("Groups of 25 or more need a special-use permit")
            && !projection.contains("Seasonal road closure notices"),
        "{projection}"
    );

    let found = success(evidence(
        state,
        &[
            "search",
            "panels",
            "day-use pass costs 7 credits per vehicle",
        ],
    ));
    assert_eq!(found["match_outcome"], "matched");
    let passage = success(evidence(
        state,
        &["read", string(&found["matches"][0], "citation")],
    ));
    let content = string(&passage, "content");
    assert!(
        content.starts_with("#### Disclosure: Day-use pass")
            && content.contains("A day-use pass costs 7 credits per vehicle"),
        "{content}"
    );

    // The stored bytes alone reproduce the stored text.
    let whole = format!("cite:panels/{dominant_id}#doc");
    let replay = success(evidence(state, &["diff", &whole, &whole, "--reextract"]));
    assert_eq!(replay["comparison_mode"], "reextracted");
    assert_eq!(replay["projected_text_changed"], false);
    assert_eq!(replay["right_slice_sha256"], record["projected_sha256"]);

    // Panels holding a minority of the text stay out.
    let minor = success(import_file(
        state,
        "panels",
        &corpus.join("frontier_minor_collapsed_disclosures.html"),
        &["--url", "https://rail.example.net/travel-info/luggage"],
    ));
    let projection = stored(string(&minor, "snapshot_id"), "md");
    assert!(
        projection.contains("Every ticket includes two large bags and one small bag.")
            && !projection.contains("Folding bicycles travel free")
            && !projection.contains("Disclosure:"),
        "{projection}"
    );
}

#[test]
fn offline_pre_auto_reveal_fixture_reextracts_as_recorded_beside_fresh_snapshots() {
    let fixture_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/evidence_e2_reveal_none");
    let dir = TempStateDir::new();
    let state = dir.path();
    copy_fixture_private(&fixture_root, &state.join("evidence"));

    // The frozen store was written when snapshots pruned every collapsed panel.
    let old_id = "ev_c5a6d154c4dac8ca";
    let record: Value = serde_json::from_str(
        &fs::read_to_string(state.join(format!("evidence/prior/snapshots/{old_id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(record["extractor_version"], "pleb-extract-e2");
    assert_eq!(record["extract_options"]["reveal"], "none");
    let archived = "# Membership\n\nOpen a section below for card types and borrowing limits.";

    let old_doc = format!("cite:prior/{old_id}#doc");
    let read = success(evidence(state, &["read", &old_doc, "--verify-blob"]));
    assert_eq!(read["content"], archived);
    assert_eq!(read["integrity"]["projection_verified"], true);
    assert_eq!(read["integrity"]["blob_verified"], true);

    // Re-extraction follows the recorded policy, so archived citations keep their bytes.
    let replay = success(evidence(
        state,
        &["diff", &old_doc, &old_doc, "--reextract"],
    ));
    assert_eq!(replay["comparison_mode"], "reextracted");
    assert_eq!(replay["projected_text_changed"], false);
    assert_eq!(replay["right_slice_sha256"], record["projected_sha256"]);

    // The same bytes saved today keep the panels that hold most of the text.
    let blob = fs::read(state.join(format!(
        "evidence/prior/blobs/{}.blob",
        string(&record, "acquired_sha256")
    )))
    .unwrap();
    let page = write_input(state, "membership.html", &blob);
    let fresh = success(import_file(
        state,
        "prior",
        &page,
        &["--url", "https://library.example.org/membership"],
    ));
    assert_eq!(fresh["acquired_sha256"], record["acquired_sha256"]);
    assert_eq!(
        fresh["extractor_version"],
        pleb::evidence::current_extractor_version()
    );
    let fresh_id = string(&fresh, "snapshot_id");
    let fresh_text =
        fs::read_to_string(state.join(format!("evidence/prior/snapshots/{fresh_id}.md"))).unwrap();
    assert!(
        fresh_text.starts_with(archived)
            && fresh_text.contains("#### Disclosure: Card types")
            && fresh_text.contains("A visitor card costs 12 credits")
            && fresh_text.contains("#### Disclosure: Borrowing limits"),
        "{fresh_text}"
    );

    // The pair differs by extractor, not by source, in stored and re-extracted mode.
    let (left, right) = (format!("prior/{old_id}"), format!("prior/{fresh_id}"));
    for extra in [&[][..], &["--reextract"][..]] {
        let mut args = vec!["diff", left.as_str(), right.as_str()];
        args.extend_from_slice(extra);
        let diff = success(evidence(state, &args));
        assert_eq!(diff["source_bytes_changed"], false, "{extra:?}");
        assert_eq!(diff["projected_text_changed"], true, "{extra:?}");
        assert_eq!(diff["extractor_version_changed"], true, "{extra:?}");
    }

    let verified = success(evidence(state, &["verify", "prior"]));
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["snapshots_verified"], 2);
}

#[test]
fn offline_unsupported_schema_version_distinguished_from_corruption_and_verify_detects_tamper() {
    use pleb::fetch::sha256_hex;

    let dir = TempStateDir::new();
    let state = dir.path();

    // Missing state dir: `evidence verify` without collection is read-only and non-creating.
    let empty_verify = success(evidence(state, &["verify"]));
    assert_eq!(empty_verify["ok"], true);
    assert_eq!(empty_verify["collections_checked"], 0);
    assert!(!state.join("evidence").exists());

    // Create a healthy collection with one snapshot.
    let input = write_input(
        state,
        "policy.md",
        b"# Policy\n\n## Durability\n\nArchived snapshots survive upgrades.\n",
    );
    let imported = success(import_file(state, "audit", &input, &[]));
    let snap_id = string(&imported, "snapshot_id").to_string();
    let citation = format!("cite:audit/{snap_id}#doc");

    // 1. Crash-injection orphans: leftover .tmp files and unreferenced snapshot/blob files.
    fs::write(state.join("evidence/audit/.tmp-manifest"), b"partial").unwrap();
    fs::write(
        state.join("evidence/audit/snapshots/ev_deadbeef01234567.json"),
        b"{}",
    )
    .unwrap();
    let zero_digest = "0".repeat(64);
    fs::write(
        state.join(format!("evidence/audit/blobs/{zero_digest}.blob")),
        b"orphan",
    )
    .unwrap();
    let with_orphans = success(evidence(state, &["verify", "audit"]));
    assert_eq!(with_orphans["ok"], true);
    assert_eq!(
        with_orphans["collections"][0]["orphan_files"]
            .as_array()
            .unwrap()
            .len(),
        3,
        "{with_orphans}"
    );
    // Final files without a matching durable intent need a local decision.
    let input2 = write_input(state, "policy2.md", b"# Policy 2\n\nSecond snapshot.\n");
    error(
        import_file(state, "audit", &input2, &[]),
        8,
        "integrity_mismatch",
    );
    {
        use pleb::evidence::ops::{recover_evidence, RecoveryAction};
        use std::os::unix::fs::PermissionsExt;
        let name = CollectionName::parse("audit").unwrap();
        for file in [
            state.join("evidence/audit/snapshots/ev_deadbeef01234567.json"),
            state.join(format!("evidence/audit/blobs/{zero_digest}.blob")),
        ] {
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        for id in ["ev_deadbeef01234567", &zero_digest] {
            let preview = recover_evidence(state, &name, RecoveryAction::Preview).unwrap();
            recover_evidence(
                state,
                &name,
                RecoveryAction::Purge {
                    id,
                    preview: &preview.preview,
                },
            )
            .unwrap();
        }
    }
    let _ = success(import_file(state, "audit", &input2, &[]));
    let after_gc = success(evidence(state, &["verify", "audit"]));
    assert_eq!(after_gc["ok"], true);
    assert!(after_gc["collections"][0].get("orphan_files").is_none());

    // 2. Future snapshot record schema_version (even with unknown fields & updated digest)
    //    reports `unsupported_schema_version` (exit 8), NOT `integrity_mismatch`.
    let snap_path = state.join(format!("evidence/audit/snapshots/{snap_id}.json"));
    let orig_snap = fs::read(&snap_path).unwrap();
    let manifest_path = state.join("evidence/audit/manifest.json");
    let orig_manifest = fs::read(&manifest_path).unwrap();

    let future_record = br#"{"schema_version":4294967297,"future_only_field":true}"#;
    fs::write(&snap_path, future_record).unwrap();
    let mut manifest_val: Value = serde_json::from_slice(&orig_manifest).unwrap();
    let old_entry_bytes = manifest_val["snapshots"][&snap_id]["bytes_on_disk"]
        .as_u64()
        .unwrap();
    let proj_bytes = old_entry_bytes - orig_snap.len() as u64;
    let new_entry_bytes = proj_bytes + future_record.len() as u64;
    manifest_val["snapshots"][&snap_id]["record_sha256"] = json!(sha256_hex(future_record));
    manifest_val["snapshots"][&snap_id]["bytes_on_disk"] = json!(new_entry_bytes);
    manifest_val["total_bytes"] =
        json!(manifest_val["total_bytes"].as_u64().unwrap() - old_entry_bytes + new_entry_bytes);
    fs::write(&manifest_path, serde_json::to_vec(&manifest_val).unwrap()).unwrap();

    // Both cached and legacy summaries must report the future version.
    error(
        evidence(state, &["list", "audit"]),
        8,
        "unsupported_schema_version",
    );
    manifest_val["snapshots"][&snap_id]
        .as_object_mut()
        .unwrap()
        .remove("unit_count");
    fs::write(&manifest_path, serde_json::to_vec(&manifest_val).unwrap()).unwrap();
    error(
        evidence(state, &["list", "audit"]),
        8,
        "unsupported_schema_version",
    );
    assert_eq!(fs::read(&snap_path).unwrap(), future_record);

    let read_err = error(
        evidence(state, &["read", &citation]),
        8,
        "unsupported_schema_version",
    );
    assert!(string(&read_err, "hint").contains("Upgrade pleb"));
    let verify_future_snap = evidence(state, &["verify", "audit"]);
    assert_eq!(verify_future_snap.status.code(), Some(8));
    let verify_json: Value = serde_json::from_slice(&verify_future_snap.stdout).unwrap();
    assert_eq!(verify_json["ok"], false);
    assert_eq!(
        verify_json["collections"][0]["issues"][0]["kind"],
        "unsupported_schema_version"
    );

    // 3. Future manifest schema_version (missing v1 fields) also reports
    //    `unsupported_schema_version` (exit 8) rather than corruption.
    fs::write(&snap_path, &orig_snap).unwrap();
    fs::write(&manifest_path, br#"{"schema_version":99,"v2_only":true}"#).unwrap();
    error(
        evidence(state, &["list", "audit"]),
        8,
        "unsupported_schema_version",
    );
    let verify_future_manifest = evidence(state, &["verify", "audit"]);
    assert_eq!(verify_future_manifest.status.code(), Some(8));
    let verify_json: Value = serde_json::from_slice(&verify_future_manifest.stdout).unwrap();
    assert_eq!(verify_json["ok"], false);
    assert_eq!(verify_json["collections"][0]["schema_version"], 99);
    assert_eq!(
        verify_json["collections"][0]["issues"][0]["kind"],
        "unsupported_schema_version"
    );

    // 4. Restoring manifest and tampering with blob bytes reports `integrity_mismatch` (exit 8).
    fs::write(&manifest_path, &orig_manifest).unwrap();
    let blob_digest = manifest_val["snapshots"][&snap_id]["acquired_sha256"]
        .as_str()
        .unwrap();
    let blob_path = state.join(format!("evidence/audit/blobs/{blob_digest}.blob"));
    let mut blob_bytes = fs::read(&blob_path).unwrap();
    blob_bytes[0] ^= 0xff;
    fs::write(&blob_path, &blob_bytes).unwrap();
    let verify_tamper = evidence(state, &["verify", "audit"]);
    assert_eq!(verify_tamper.status.code(), Some(8));
    let verify_json: Value = serde_json::from_slice(&verify_tamper.stdout).unwrap();
    assert_eq!(verify_json["ok"], false);
    assert_eq!(
        verify_json["collections"][0]["issues"][0]["kind"],
        "integrity_mismatch"
    );
}

#[tokio::test]
async fn status_exposes_mcp_evidence_collections_without_touching_disk_when_absent() {
    use pleb::context::RuntimeContext;
    use pleb::schema::{contract_catalog, SchemaOperation};

    let dir = TempStateDir::new();
    let state = dir.path();

    // 1. Fresh state dir: neither CLI `status --json` nor MCP `pleb_status` creates `evidence/`.
    let cli_empty = plain_command(state)
        .args(["status", "--json", "--no-daemon"])
        .output()
        .unwrap();
    assert!(cli_empty.status.success(), "{:?}", cli_empty.stderr);
    let cli_empty_json: Value = serde_json::from_slice(&cli_empty.stdout).unwrap();
    assert!(cli_empty_json.get("evidence_collections").is_none());
    assert!(
        !state.join("evidence").exists(),
        "status must not create evidence/ directory when absent"
    );

    // 2. Initialize one private (none), one read-only, and one read-write collection.
    success(evidence(state, &["init", "private-col"]));
    success(evidence(
        state,
        &["init", "reader-col", "--mcp-access", "read-only"],
    ));
    success(evidence(
        state,
        &["init", "writer-col", "--mcp-access", "read-write"],
    ));

    // 3. CLI `status --json` and plain `status` surface only the MCP-exposed collections.
    let cli_out = plain_command(state)
        .args(["status", "--json", "--no-daemon"])
        .output()
        .unwrap();
    assert!(cli_out.status.success());
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    let expected = json!([
        {"collection": "reader-col", "mcp_access": "read_only"},
        {"collection": "writer-col", "mcp_access": "read_write"},
    ]);
    assert_eq!(cli_json["evidence_collections"], expected);
    let catalog = contract_catalog(SchemaOperation::Status);
    assert!(
        common::schema_accepts_strict(
            &catalog["outputs"]["cli_json"],
            &catalog["outputs"]["cli_json"],
            &cli_json
        ),
        "CLI status JSON must conform to StatusJson schema: {cli_json}"
    );

    let cli_plain = plain_command(state)
        .args(["status", "--no-daemon"])
        .output()
        .unwrap();
    let plain_text = String::from_utf8_lossy(&cli_plain.stdout);
    assert!(
        plain_text.contains(
            "Evidence collections (MCP): reader-col (read_only), writer-col (read_write)"
        ),
        "{plain_text}"
    );

    // 4. MCP `pleb_status` exposes the same list and conforms to McpStatusJson schema.
    let mut mcp = McpTestClient::spawn_io(Arc::new(
        RuntimeContext::new(test_runtime_config(state)).unwrap(),
    ));
    mcp.initialize(1, "2025-06-18").await;
    let reply = mcp.call_tool(2, "pleb_status", json!({})).await;
    mcp.shutdown().await.unwrap();

    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let structured = &reply["result"]["structuredContent"];
    assert_eq!(structured["evidence_collections"], expected);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Evidence: 2 exposed"),
        "{reply}"
    );
    assert!(
        common::schema_accepts_strict(
            &catalog["outputs"]["mcp_status_json"],
            &catalog["outputs"]["mcp_status_json"],
            structured
        ),
        "MCP status must conform to McpStatusJson schema: {structured}"
    );
}

#[tokio::test]
async fn fetch_save_evidence_captures_in_one_request_and_enforces_public_custody() {
    use pleb::context::RuntimeContext;
    use pleb::evidence::ops::fetch_with_saved_evidence;
    use pleb::evidence::{CollectionName, EvidenceError, EvidenceStore};
    use pleb::extract::ExtractOptions;
    use pleb::history::{
        list_history, update_history_config, HistoryConfigUpdate, HistoryMode, HistoryPayload,
    };
    const NEGOTIATED: &[u8] = b"# Negotiated article\n\nSource selection survives archiving.\n";
    let server = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok("text/plain", "User-agent: *\nDisallow: /secret\nAllow: /\n"),
        "/variant" if req.accepts("text/markdown") => MockHttpResponse::build(
            "200 OK",
            "text/markdown; charset=utf-8",
            &[("Vary", "Accept")],
            NEGOTIATED,
        ),
        "/variant" => MockHttpResponse::ok("text/html", "<main>Regular HTML article.</main>"),
        "/article" => MockHttpResponse::build(
            "200 OK",
            "text/html; charset=utf-8",
            &[("Cache-Control", "public, max-age=60")],
            b"<html><head><title>Rust Custody</title></head><body><main><h1>Overview</h1><p>Single request public capture preserves full custody.</p><h2>Guarantees</h2><p>Exact SHA-256 attestation.</p></main></body></html>",
        ),
        "/nostore" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[("Cache-Control", "no-store")],
            b"<html><body><h1>Private</h1><p>Do not archive.</p></body></html>",
        ),
        "/cookie" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[("Set-Cookie", "sid=abc; HttpOnly")],
            b"<html><body><h1>Session</h1><p>Sets cookie.</p></body></html>",
        ),
        "/secret" => MockHttpResponse::ok("text/html", "<html><body><h1>Secret</h1><p>Blocked by robots.</p></body></html>"),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
    })
    .await;

    let dir = TempStateDir::new();
    let state = dir.path();
    let col: CollectionName = "research".parse().unwrap();
    let mut cfg = test_runtime_config(state);
    cfg.allow_local_mcp_batch_for_tests = true;
    let ctx = RuntimeContext::new(cfg).unwrap();
    let article_url = server.url("/article");

    // 1. Missing collection fails with NotFound and makes ZERO origin requests.
    let err = fetch_with_saved_evidence(&ctx, &col, &article_url, &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, EvidenceError::NotFound(_)), "{err:?}");
    assert_eq!(server.hits_for("/article"), 0);

    // 2. Initialize collection, then capture + project outline in ONE origin request.
    success(evidence(state, &["init", "research"]));
    let out = fetch_with_saved_evidence(
        &ctx,
        &col,
        &article_url,
        &FetchOptions {
            extract: ExtractOptions {
                outline: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let receipt = out.evidence.unwrap();
    assert_eq!(
        server.hits_for("/article"),
        1,
        "fetch --save-evidence must issue exactly one origin document request"
    );
    assert!(
        out.content.contains("Overview") && out.content.contains("Guarantees"),
        "{}",
        out.content
    );
    assert!(receipt.citation.starts_with("cite:research/ev_"));
    assert!(!out.content.contains("Single request public capture"));
    let snapshot = state.join(format!(
        "evidence/research/snapshots/{}.json",
        receipt.snapshot_id
    ));
    let archived: Value = serde_json::from_slice(&fs::read(snapshot).unwrap()).unwrap();
    assert_eq!(archived["units"].as_array().unwrap().len(), 3);

    // Verify the saved citation replays cleanly via `pleb evidence read`.
    let replayed = success(evidence(state, &["read", &receipt.citation]));
    assert!(
        replayed["content"]
            .as_str()
            .unwrap()
            .contains("Single request public capture preserves full custody."),
        "{replayed}"
    );

    // 3. Custody refusals (no-store, Set-Cookie, robots Disallow) fail closed with zero new snapshots.
    for path in ["/nostore", "/cookie", "/secret"] {
        let bad_url = server.url(path);
        let err = fetch_with_saved_evidence(&ctx, &col, &bad_url, &FetchOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(err, EvidenceError::Fetch(_)),
            "expected Fetch refusal for {path}, got {err:?}"
        );
    }
    let store = EvidenceStore::open_existing(state).unwrap().unwrap();
    assert_eq!(
        store.list_snapshots(&col).unwrap().snapshots.len(),
        1,
        "refused responses must never commit snapshots"
    );

    update_history_config(
        state,
        HistoryConfigUpdate {
            mode: Some(HistoryMode::Metadata),
            include_local: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    let expected = sha256_hex(NEGOTIATED);
    let url = server.url("/variant");
    let options = FetchOptions {
        source: pleb::policy::SourceMode::Negotiate,
        expected_sha256: Some(expected.parse().unwrap()),
        no_cache: true,
        respect_robots: true,
        ..Default::default()
    };
    let direct = fetch_document(&ctx, &url, &options).await.unwrap();
    let archived = fetch_with_saved_evidence(&ctx, &col, &url, &options)
        .await
        .unwrap();
    let requests = server.recorded();
    let requests: Vec<_> = requests
        .iter()
        .filter(|req| req.route() == "/variant")
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].accepts("text/markdown"));
    assert_eq!(requests[0].header("accept"), requests[1].header("accept"));
    assert_eq!(direct.content, archived.content);
    assert_eq!(direct.content_type, archived.content_type);
    assert_eq!(direct.acquired_sha256, expected);
    assert_eq!(archived.acquired_sha256, expected);
    assert_eq!(
        store.read_verified_blob(&col, &expected).unwrap(),
        NEGOTIATED
    );
    let receipt = archived.evidence.unwrap();
    let records = list_history(state, &Default::default()).unwrap().records;
    assert_eq!(records.len(), 2, "{records:?}");
    let mut linked = 0;
    for record in records {
        let HistoryPayload::Fetch(fetch) = record.payload else {
            panic!("duplicate non-fetch history")
        };
        assert_eq!(fetch.request_url, url);
        assert_eq!(fetch.source_mode.as_deref(), Some("negotiate"));
        assert_eq!(fetch.acquired_sha256.as_ref(), Some(&expected));
        assert_eq!(fetch.raw_bytes as usize, NEGOTIATED.len());
        if let Some(link) = fetch.evidence {
            assert_eq!(link.citation, receipt.citation);
            linked += 1;
        }
    }
    assert_eq!(linked, 1);

    // 4. CLI `--save-evidence` rejects incompatible flags upfront.
    for bad_args in [
        vec![
            "fetch",
            "--save-evidence",
            "research",
            "--robots",
            "ignore",
            "https://example.com",
        ],
        vec![
            "fetch",
            "--save-evidence",
            "research",
            "--render",
            "cef",
            "https://example.com",
        ],
        vec![
            "fetch",
            "--save-evidence",
            "research",
            "--source",
            "literal",
            "https://example.com",
        ],
        vec![
            "fetch",
            "--save-evidence",
            "research",
            "--proxy",
            "http://127.0.0.1:8080",
            "https://example.com",
        ],
        vec![
            "fetch",
            "--save-evidence",
            "research",
            "https://a.example",
            "https://b.example",
        ],
    ] {
        let out = plain_command(state).args(&bad_args).output().unwrap();
        assert!(!out.status.success(), "should reject {bad_args:?}");
    }
    // Omitting `--robots` with `--save-evidence` passes CLI validation (robots is enforced automatically)
    // and reaches collection lookup cleanly.
    let missing_col = plain_command(state)
        .args([
            "fetch",
            "--no-daemon",
            "--save-evidence",
            "does-not-exist",
            "--json",
            "https://example.com",
        ])
        .output()
        .unwrap();
    assert!(!missing_col.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing_col.stderr);
    assert!(
        missing_stderr.contains("not_found") && !missing_stderr.contains("robots"),
        "omitting --robots must not fail robots validation, got stderr: {missing_stderr}"
    );
}

#[test]
fn h5_excerpt_clipped_feed_persists_completeness_flags_and_legacy_records_verify() {
    use pleb::evidence::ops::verify_evidence;
    use pleb::evidence::SnapshotId;
    use pleb::extract::CompletenessFlags;

    configure_environment();
    let state = TempStateDir::new();
    let long_body = format!("{} UNIQUE_TAIL_TOKEN_99", "alpha beta gamma ".repeat(30));
    assert!(long_body.len() > 360);
    let rss = format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Notes</title><item><title>Entry One</title><link>https://example.org/entry-1</link><description>{long_body}</description></item></channel></rss>"#
    );
    let clipped_path = write_input(state.path(), "clipped.xml", rss.as_bytes());
    let imported = success(import_file(
        state.path(),
        "feeds",
        &clipped_path,
        &["--content-type", "application/rss+xml"],
    ));
    assert_eq!(imported["content_outcome"], "complete");
    let snap_id = SnapshotId::parse(string(&imported, "snapshot_id")).unwrap();
    let col = CollectionName::parse("feeds").unwrap();

    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let read = store
        .read_snapshot_and_projection(&col, &snap_id, true)
        .unwrap();
    let expected_flag = CompletenessFlags::EXCERPT_CLIPPED.bits();
    assert_eq!(read.record.completeness_flags, Some(expected_flag));
    assert_eq!(read.record.warning, None);

    let record_path = state
        .path()
        .join("evidence/feeds/snapshots")
        .join(format!("{snap_id}.json"));
    let record_json: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    assert_eq!(record_json["completeness_flags"], expected_flag);

    // Search keeps `no_match` distinct from certified source absence.
    let search = success(evidence(
        state.path(),
        &["search", "feeds", "UNIQUE_TAIL_TOKEN_99"],
    ));
    assert_eq!(search["match_outcome"], "no_match");
    assert_eq!(search["total_matches"], 0);
    assert!(search.get("certified_absent").is_none());

    // A short 1-entry feed records `Some(0)` (known zero losses), distinct from legacy `None`.
    let short_rss = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Short</title><item><title>Brief</title><link>https://example.org/brief</link><description>Short summary text.</description></item></channel></rss>"#;
    let short_path = write_input(state.path(), "short.xml", short_rss.as_bytes());
    let short_imported = success(import_file(
        state.path(),
        "feeds",
        &short_path,
        &["--content-type", "application/rss+xml"],
    ));
    let short_id = SnapshotId::parse(string(&short_imported, "snapshot_id")).unwrap();
    let short_read = store
        .read_snapshot_and_projection(&col, &short_id, true)
        .unwrap();
    assert_eq!(short_read.record.completeness_flags, Some(0));

    // Legacy snapshot JSON without `completeness_flags` deserializes as `None` and still verifies.
    let old_len = fs::metadata(&record_path).unwrap().len();
    let manifest_path = state.path().join("evidence/feeds/manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let total = manifest["total_bytes"].as_u64().unwrap();
    let stored = manifest["snapshots"][snap_id.as_str()]["bytes_on_disk"]
        .as_u64()
        .unwrap();
    let mut rewrite = |record: &Value| {
        let payload = serde_json::to_vec(record).unwrap();
        let len = payload.len() as u64;
        let entry = manifest["snapshots"][snap_id.as_str()]
            .as_object_mut()
            .unwrap();
        entry.remove("structure_sha256");
        if let Some(sequence) = record.get("capture_seq") {
            entry.insert("capture_seq".into(), sequence.clone());
        } else {
            entry.remove("capture_seq");
        }
        entry.insert("record_sha256".into(), json!(sha256_hex(&payload)));
        entry.insert("bytes_on_disk".into(), json!(stored - old_len + len));
        manifest["total_bytes"] = json!(total - old_len + len);
        fs::write(&record_path, &payload).unwrap();
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    };

    // Removing the structure, rewriting the version and rebuilding all
    // outer checksums must still fail the original citation identity.
    let mut legacy_json = record_json;
    legacy_json["schema_version"] = json!(1);
    legacy_json.as_object_mut().unwrap().remove("structure");
    for sequence in [legacy_json["capture_seq"].as_u64(), Some(0), None] {
        if let Some(sequence) = sequence {
            legacy_json["capture_seq"] = json!(sequence);
        } else {
            legacy_json.as_object_mut().unwrap().remove("capture_seq");
        }
        rewrite(&legacy_json);
        assert!(store
            .read_snapshot_and_projection(&col, &snap_id, true)
            .is_err());
        assert!(!verify_evidence(state.path(), Some(&col)).unwrap().ok);
    }

    // Pre-sequence v1 records can still replay their exact projection.
    legacy_json["extractor_version"] = json!("pleb-extract-e8");
    legacy_json
        .as_object_mut()
        .unwrap()
        .remove("completeness_flags");
    rewrite(&legacy_json);
    let legacy_read = store
        .read_snapshot_and_projection(&col, &snap_id, true)
        .unwrap();
    assert_eq!(legacy_read.record.completeness_flags, None);
    let report = verify_evidence(state.path(), Some(&col)).unwrap();
    assert!(report.ok, "{report:?}");
}

fn pdf_with_orphan_form_field() -> Vec<u8> {
    fn assemble_pdf(objects: &[String]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    let p1 = "BT /F1 12 Tf 72 720 Td (Page one contract text.) Tj ET\n";
    let p2 = "BT /F1 12 Tf 72 720 Td (Page two closing text.) Tj ET\n";
    assemble_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm 8 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        format!("<< /Length {} >>\nstream\n{p1}endstream", p1.len()),
        format!("<< /Length {} >>\nstream\n{p2}endstream", p2.len()),
        "<< /Fields [9 0 R] >>".into(),
        "<< /FT /Tx /T (orphan_code) /V (ORPHAN_VALUE_77) >>".into(),
    ])
}

#[tokio::test]
async fn saved_pdf_cap_matches_fresh_output_and_preserves_page_and_form_citations() {
    use pleb::evidence::ops::{fetch_with_saved_evidence, init_collection};
    use pleb::extract::{pdf::extract_pdf_supervised, ExtractOptions, SourceAccess};
    let state = TempStateDir::new();
    let context = RuntimeContext::new(real_runtime(state.path())).unwrap();
    let collection = "contracts".parse().unwrap();
    init_collection(state.path(), &collection, 1 << 20, 4, McpAccess::None).unwrap();
    let origin = Origin::start().await;
    let pdf = pdf_with_orphan_form_field();
    origin.serve("/contract.pdf", Response::pdf(pdf.clone()));
    let options = FetchOptions {
        extract: ExtractOptions {
            source_access: SourceAccess::OriginalBytes,
            max_bytes: Some(61),
            cut_line_bytes: 8,
            ..Default::default()
        },
        ..Default::default()
    };
    let output = fetch_with_saved_evidence(
        &context,
        &collection,
        &origin.url("/contract.pdf"),
        &options,
    )
    .await
    .unwrap();
    assert_eq!(origin.server.hits_for("/contract.pdf"), 1);
    let fresh = extract_pdf_supervised(&pdf, &options.extract, Some(Path::new(BINARY)))
        .await
        .unwrap()
        .document;
    assert!(output.truncated && output.next_offset.is_some());
    assert_eq!(output.content, fresh.content);
    assert_eq!(output.next_offset, fresh.next_offset);
    assert_eq!(output.slice_origin, fresh.slice_origin);
    assert_eq!(output.warning, fresh.warning);
    assert_eq!(
        output.history_projected_text_sha256,
        fresh.projected_text_sha256
    );
    assert_eq!(output.history_headings, fresh.pre_slice_headings);
    assert!(!output.content.contains("ORPHAN_VALUE_77"));

    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let id = output.evidence.unwrap().snapshot_id;
    let read = |locator: &str| {
        let citation = format!("cite:{collection}/{id}#{locator}").parse().unwrap();
        store.read_citation(&citation, true).unwrap()
    };
    let page = read("page:2");
    let tail = read("tail");
    assert_eq!(page.byte_range.end, tail.byte_range.start);
    assert!(page.passage().contains("Page two closing text."));
    assert!(!page.passage().contains("ORPHAN_VALUE_77"));
    assert!(tail.passage().contains("ORPHAN_VALUE_77"));
    assert_eq!(
        store
            .read_verified_blob(&collection, &output.acquired_sha256)
            .unwrap(),
        pdf
    );
}

#[tokio::test]
async fn saved_pdf_digest_failure_precedes_extraction_and_display_failure_keeps_receipt() {
    use pleb::evidence::ops::{fetch_with_saved_evidence, init_collection};
    use pleb::extract::{ExtractOptions, OutputFormat};
    use pleb::history::{
        list_history, update_history_config, HistoryConfigUpdate, HistoryMode, HistoryPayload,
    };

    let state = TempStateDir::new();
    let mut config = real_runtime(state.path());
    // Run the real canonical worker. Fail only a second, distinct display request.
    symlink(BINARY, state.join("worker.pleb")).unwrap();
    common::write_executable(
        &state.join("worker"),
        r#"#!/bin/sh
set -eu
if test -e "$0.first"; then
    : > "$0.second"
    exit 1
fi
: > "$0.first"
exec "$0.pleb" "$@"
"#,
    );
    config.pdf_worker_executable = Some(state.join("worker"));
    let context = RuntimeContext::new(config).unwrap();
    let collection = "contracts".parse().unwrap();
    init_collection(state.path(), &collection, 1 << 20, 4, McpAccess::None).unwrap();
    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let origin = Origin::start().await;
    let pdf = build_minimal_text_pdf(&["Retain this full contract even after failed delivery."]);
    let digest = sha256_hex(&pdf);
    origin.serve("/contract.pdf", Response::pdf(pdf));
    let url = origin.url("/contract.pdf");
    let mut opts = FetchOptions {
        extract: ExtractOptions {
            max_bytes: Some(37),
            ..Default::default()
        },
        expected_sha256: Some("0".repeat(64).parse().unwrap()),
        ..Default::default()
    };
    let err = fetch_with_saved_evidence(&context, &collection, &url, &opts)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "digest_mismatch");
    assert!(!state.join("worker.first").exists());
    assert!(store
        .list_snapshots(&collection)
        .unwrap()
        .snapshots
        .is_empty());

    update_history_config(
        state.path(),
        HistoryConfigUpdate {
            mode: Some(HistoryMode::Metadata),
            include_local: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    opts.expected_sha256 = Some(digest.parse().unwrap());
    opts.extract.format = OutputFormat::Text;
    let err = fetch_with_saved_evidence(&context, &collection, &url, &opts)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "unsupported_content_type");
    assert!(state.join("worker.second").exists());
    assert_eq!(
        store.list_snapshots(&collection).unwrap().snapshots.len(),
        1
    );
    let mut history = list_history(state.path(), &Default::default())
        .unwrap()
        .records;
    assert_eq!(history.len(), 1);
    let HistoryPayload::Fetch(fetch) = history.pop().unwrap().payload else {
        panic!("expected a fetch receipt")
    };
    assert_eq!(
        fetch.error_kind.as_deref(),
        Some("unsupported_content_type")
    );
    let receipt = fetch.evidence.unwrap();
    let saved = store
        .read_citation(&receipt.citation.parse().unwrap(), true)
        .unwrap();
    assert_eq!(saved.record.acquired_sha256, digest);
    assert!(saved
        .passage()
        .contains("Retain this full contract even after failed delivery."));
}

#[tokio::test]
async fn cancelled_capped_pdf_is_reaped_before_a_clean_retry() {
    use pleb::evidence::ops::{fetch_with_saved_evidence, init_collection};
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let state = TempStateDir::new();
    let mut config = real_runtime(state.path());
    // Pause the first launch at the exec boundary to avoid racing a small PDF.
    symlink(BINARY, state.join("worker.pleb")).unwrap();
    common::write_executable(
        &state.join("worker"),
        r#"#!/bin/sh
set -eu
if ! test -e "$0.pid"; then
    echo $$ > "$0.pid"
    kill -STOP $$
fi
exec "$0.pleb" "$@"
"#,
    );
    config.pdf_worker_executable = Some(state.join("worker"));
    let context = RuntimeContext::new(config).unwrap();
    let collection = "contracts".parse().unwrap();
    init_collection(state.path(), &collection, 1 << 20, 1, McpAccess::None).unwrap();
    let origin = Origin::start().await;
    origin.serve("/contract.pdf", Response::pdf(pdf_with_orphan_form_field()));
    let url = origin.url("/contract.pdf");
    let mut options = FetchOptions::default();
    options.extract.max_bytes = Some(37);
    let capture = || fetch_with_saved_evidence(&context, &collection, &url, &options);
    let launched = async {
        loop {
            if let Some(pid) = fs::read_to_string(state.join("worker.pid"))
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            {
                return pid;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    let pid = tokio::select! {
        result = capture() => panic!("unexpected capture result {result:?}"),
        pid = timeout(Duration::from_secs(5), launched) => pid.expect("PDF worker did not launch"),
    };
    // Signal zero checks existence, including zombies, without sending a signal.
    timeout(Duration::from_secs(3), async {
        while unsafe { libc::kill(pid, 0) } == 0 {
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    })
    .await
    .expect("cancelled PDF worker was not reaped");
    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    assert!(store
        .list_snapshots(&collection)
        .unwrap()
        .snapshots
        .is_empty());
    assert!(capture().await.unwrap().truncated);
    assert_eq!(
        store.list_snapshots(&collection).unwrap().snapshots.len(),
        1
    );
}

#[test]
fn h7_pdf_orphan_form_field_gets_non_page_document_tail_unit() {
    configure_environment();
    let pdf = pdf_with_orphan_form_field();
    let state = TempStateDir::new();
    let pdf_path = write_input(state.path(), "contract.pdf", &pdf);
    let imported = success(import_file(state.path(), "docs", &pdf_path, &[]));
    let snap_id = string(&imported, "snapshot_id");

    let page2 = success(evidence(
        state.path(),
        &["read", &format!("cite:docs/{snap_id}#page:2")],
    ));
    let tail = success(evidence(
        state.path(),
        &["read", &format!("cite:docs/{snap_id}#tail")],
    ));

    let page2_content = string(&page2, "content");
    let tail_content = string(&tail, "content");
    assert_eq!(page2["unit_kind"], "pdf_page");
    assert!(
        page2_content.contains("Page two closing text."),
        "{page2_content}"
    );
    assert!(!page2_content.contains("Form Fields"), "{page2_content}");
    assert!(!page2_content.contains("orphan_code"), "{page2_content}");
    assert!(
        !page2_content.contains("ORPHAN_VALUE_77"),
        "{page2_content}"
    );
    assert_eq!(page2["byte_end"], tail["byte_start"]);

    assert_eq!(tail["unit_kind"], "document");
    assert_eq!(tail["heading"], "Form Fields");
    assert!(tail_content.starts_with("## Form Fields"), "{tail_content}");
    assert!(tail_content.contains("orphan_code"), "{tail_content}");
    assert!(tail_content.contains("ORPHAN_VALUE_77"), "{tail_content}");
}

#[tokio::test]
async fn h11_evidence_import_preserves_svg_projection_for_text_plain_svg_urls() {
    use pleb::evidence::SnapshotId;
    configure_environment();
    let state = TempStateDir::new();
    let svg = br#"<?xml version="1.0"?><svg><title>Pipeline</title><path d="M0 0"/><text>Ingest</text></svg>"#;
    let options = CanonicalExtractOptions::canonical().to_extract_options();
    let store_url = "https://example.org/assets/pipeline.svg";
    let expected = pleb::extract::extract_document_bytes(
        svg,
        &url::Url::parse(store_url).unwrap(),
        Some("image/svg+xml"),
        &options,
    )
    .unwrap();

    for (col_name, source_url, mime, expected_recipe_mime) in [
        ("svg_lower", store_url, "text/plain", "image/svg+xml"),
        (
            "svg_upper",
            "https://example.org/assets/PIPELINE.SVG",
            "text/plain; charset=utf-8",
            "image/svg+xml; charset=utf-8",
        ),
    ] {
        let mut child = command(state.path())
            .args([
                "evidence",
                "import",
                col_name,
                "-",
                "--url",
                source_url,
                "--content-type",
                mime,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(svg).unwrap();
        let imported = success(child.wait_with_output().unwrap());
        let col = CollectionName::parse(col_name).unwrap();
        let snap_id = SnapshotId::parse(string(&imported, "snapshot_id")).unwrap();
        let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
        let read = store
            .read_snapshot_and_projection(&col, &snap_id, true)
            .unwrap();
        assert_eq!(read.record.content_type.as_deref(), Some(mime));
        assert_eq!(
            read.record.recipe,
            ProjectionRecipe::PlainText {
                content_type: Some(expected_recipe_mime.into()),
            }
        );
        assert_eq!(read.projection, expected.content);
        assert!(read.projection.contains("# Pipeline"));
        assert!(read.projection.contains("Ingest"));
        assert!(!read.projection.contains("<path"));

        let blob = store
            .read_verified_blob(&col, &read.record.acquired_sha256)
            .unwrap();
        let replayed = project_representation_offline(
            None,
            &blob,
            &read.record.recipe,
            read.record.content_type.as_deref(),
            &read.record.extract_options.to_extract_options(),
        )
        .await
        .unwrap();
        assert_eq!(replayed.document.content, expected.content);
    }

    let legacy: ProjectionRecipe =
        serde_json::from_str(r#"{"kind":"plain_text","content_type":"text/plain"}"#).unwrap();
    assert_eq!(
        legacy,
        ProjectionRecipe::PlainText {
            content_type: Some("text/plain".into()),
        }
    );
}

#[test]
fn w1_paywall_teaser_import_persists_bit16_and_marks_archived_structure_incomplete() {
    use pleb::evidence::SnapshotId;
    use pleb::extract::CompletenessFlags;

    configure_environment();
    let state = TempStateDir::new();
    let html = r#"<!doctype html><html><head><title>Paid Summary</title>
      <script type="application/ld+json">{"@type":"NewsArticle","isAccessibleForFree":false}</script>
    </head><body><main><article>
      <h1>Paid Summary</h1>
      <p>Opening teaser paragraph before the paywall.</p>
      <table><thead><tr><th>Metric</th><th>Value</th></tr></thead><tbody><tr><td>Margin</td><td>14%</td></tr></tbody></table>
    </article></main></body></html>"#;
    let input_path = write_input(state.path(), "paywall.html", html.as_bytes());
    let imported = success(import_file(
        state.path(),
        "briefings",
        &input_path,
        &["--content-type", "text/html"],
    ));
    let snap_id = SnapshotId::parse(string(&imported, "snapshot_id")).unwrap();
    let col = CollectionName::parse("briefings").unwrap();

    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let read = store
        .read_snapshot_and_projection(&col, &snap_id, true)
        .unwrap();
    let expected_flag = CompletenessFlags::PAYWALL_TRUNCATED.bits();
    assert_eq!(expected_flag, 1 << 16);
    assert_eq!(read.record.completeness_flags, Some(expected_flag));
    assert!(read
        .record
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("isAccessibleForFree=false")));

    let citation = format!("cite:briefings/{snap_id}#doc");
    let structured = success(evidence(
        state.path(),
        &["read", &citation, "--structure", "tables"],
    ));
    assert_eq!(structured["structure"]["status"], "partial");
    assert_eq!(structured["structure"]["reason"], "incomplete_structure");

    let row = success(evidence(
        state.path(),
        &["read", &citation, "--structure", "1:2"],
    ));
    assert_eq!(row["structure"]["status"], "partial");
    assert_eq!(row["structure"]["reason"], "incomplete_document");
}

#[tokio::test]
async fn p1_02_save_evidence_preserves_paid_mirror_and_hydration_find_guard() {
    use pleb::context::RuntimeContext;
    use pleb::evidence::ops::fetch_with_saved_evidence;
    use pleb::evidence::{CollectionName, EvidenceStore, SnapshotId};
    use pleb::extract::{CompletenessFlags, ExtractOptions, FindTerms};
    use pleb::fetch::ProjectionRecipe;

    // 1. Legacy archived MarkdownMirror JSON without `is_paid_content` replays cleanly as false.
    let legacy_json = r#"{"kind":"markdown_mirror","html_final_url":"https://example.org/a","mirror_url":"https://example.org/a.md"}"#;
    let decoded: ProjectionRecipe = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(
        decoded,
        ProjectionRecipe::MarkdownMirror {
            html_final_url: "https://example.org/a".into(),
            mirror_url: "https://example.org/a.md".into(),
            is_paid_content: false,
        }
    );
    let reencoded = serde_json::to_string(&decoded).unwrap();
    assert!(
        !reencoded.contains("is_paid_content"),
        "non-paid mirror omits default field: {reencoded}"
    );

    let blob = "x".repeat(12_000);
    let hydration_html = format!(
        "<!doctype html><html><head><title>Hydrated Pricing</title></head><body><main><h1>Plans</h1><p>Overview text before client-side hydration renders the pricing table.</p></main><script id=\"__NEXT_DATA__\" type=\"application/json\">{{\"plans\":\"{blob}\"}}</script></body></html>"
    );
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/paid" => MockHttpResponse::build(
            "200 OK",
            "text/html; charset=utf-8",
            &[
                ("Cache-Control", "public, max-age=60"),
                ("Link", "</paid.md>; rel=\"alternate\"; type=\"text/markdown\""),
            ],
            br#"<!doctype html><html><head><title>Paid Story</title><script type="application/ld+json">{"@type":"NewsArticle","isAccessibleForFree":false}</script></head><body><main><h1>Paid Story</h1><p>Opening teaser paragraph before the paywall.</p></main></body></html>"#,
        ),
        "/paid.md" => MockHttpResponse::build(
            "200 OK",
            "text/markdown; charset=utf-8",
            &[("Cache-Control", "public, max-age=60")],
            b"# Paid Story\n\nOpening teaser paragraph before the paywall.\n",
        ),
        "/free" => MockHttpResponse::build(
            "200 OK",
            "text/html; charset=utf-8",
            &[
                ("Cache-Control", "public, max-age=60"),
                ("Link", "</free.md>; rel=\"alternate\"; type=\"text/markdown\""),
            ],
            b"<!doctype html><html><head><title>Free Story</title></head><body><main><h1>Free Story</h1><p>Short complete open note.</p></main></body></html>",
        ),
        "/free.md" => MockHttpResponse::build(
            "200 OK",
            "text/markdown; charset=utf-8",
            &[("Cache-Control", "public, max-age=60")],
            b"# Free Story\n\nShort complete open note.\n",
        ),
        "/hydrated" => MockHttpResponse::build(
            "200 OK",
            "text/html; charset=utf-8",
            &[("Cache-Control", "public, max-age=60")],
            hydration_html.as_bytes(),
        ),
        "/static" => MockHttpResponse::build(
            "200 OK",
            "text/html; charset=utf-8",
            &[("Cache-Control", "public, max-age=60")],
            b"<!doctype html><html><head><title>Static</title></head><body><main><h1>Static</h1><p>Plain server-rendered copy.</p></main></body></html>",
        ),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
    })
    .await;

    let state = TempStateDir::new();
    success(evidence(state.path(), &["init", "research"]));
    let col: CollectionName = "research".parse().unwrap();
    let mut cfg = test_runtime_config(state.path());
    cfg.allow_local_mcp_batch_for_tests = true;
    let ctx = RuntimeContext::new(cfg).unwrap();
    let store = EvidenceStore::open_existing(state.path()).unwrap().unwrap();
    let find_missing = FetchOptions {
        extract: ExtractOptions {
            find: FindTerms::new(["nonexistent-marker-987".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };

    // 2. Paid HTML page + clean short Markdown mirror persists PAYWALL_TRUNCATED and withholds certified_absent.
    let paid_out = fetch_with_saved_evidence(&ctx, &col, &server.url("/paid"), &find_missing)
        .await
        .unwrap();
    assert_eq!(paid_out.strategy, "markdown_mirror");
    let paid_fr = paid_out.find_result.unwrap();
    assert!(
        !paid_fr.complete && !paid_fr.certified_absent,
        "{paid_fr:?}"
    );
    assert!(
        paid_out
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("isAccessibleForFree=false")),
        "{:?}",
        paid_out.warning
    );
    let paid_snap = SnapshotId::parse(&paid_out.evidence.unwrap().snapshot_id).unwrap();
    let paid_read = store
        .read_snapshot_and_projection(&col, &paid_snap, true)
        .unwrap();
    assert_eq!(
        paid_read.record.completeness_flags.unwrap_or(0)
            & CompletenessFlags::PAYWALL_TRUNCATED.bits(),
        CompletenessFlags::PAYWALL_TRUNCATED.bits()
    );

    // Inverse: non-paid short Markdown mirror stays complete and certified_absent.
    let free_out = fetch_with_saved_evidence(&ctx, &col, &server.url("/free"), &find_missing)
        .await
        .unwrap();
    assert_eq!(free_out.strategy, "markdown_mirror");
    let free_fr = free_out.find_result.unwrap();
    assert!(free_fr.complete && free_fr.certified_absent, "{free_fr:?}");
    let free_snap = SnapshotId::parse(&free_out.evidence.unwrap().snapshot_id).unwrap();
    let free_read = store
        .read_snapshot_and_projection(&col, &free_snap, true)
        .unwrap();
    assert_eq!(
        free_read.record.completeness_flags.unwrap_or(0)
            & CompletenessFlags::PAYWALL_TRUNCATED.bits(),
        0
    );

    // 3. Large unresolved hydration payload withholds certified_absent on save-evidence --find.
    let hyd_out = fetch_with_saved_evidence(&ctx, &col, &server.url("/hydrated"), &find_missing)
        .await
        .unwrap();
    let hyd_fr = hyd_out.find_result.unwrap();
    assert!(!hyd_fr.complete && !hyd_fr.certified_absent, "{hyd_fr:?}");
    assert!(
        hyd_out
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("hydration payload")),
        "{:?}",
        hyd_out.warning
    );

    // A term that is there does not vouch for one that is not.
    for (terms, warned) in [
        (&["Plans", "nonexistent-marker-987"][..], true),
        (&["Plans"], false),
    ] {
        let mut options = find_missing.clone();
        options.extract.find = FindTerms::new(terms.iter().map(|term| term.to_string()));
        let out = fetch_with_saved_evidence(&ctx, &col, &server.url("/hydrated"), &options)
            .await
            .unwrap();
        let found = out.find_result.unwrap();
        assert!(
            found.terms.iter().all(|term| !term.certified_absent),
            "{found:?}"
        );
        assert!(found.terms[0].total_matches > 0, "{found:?}");
        assert_eq!(
            out.warning.is_some_and(|w| w.contains("hydration payload")),
            warned,
            "{terms:?}"
        );
    }

    // Inverse: ordinary static HTML page stays certified_absent.
    let static_out = fetch_with_saved_evidence(&ctx, &col, &server.url("/static"), &find_missing)
        .await
        .unwrap();
    let static_fr = static_out.find_result.unwrap();
    assert!(
        static_fr.complete && static_fr.certified_absent,
        "{static_fr:?}"
    );
    assert!(static_out.warning.is_none(), "{:?}", static_out.warning);
}
