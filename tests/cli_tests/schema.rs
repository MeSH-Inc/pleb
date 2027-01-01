use crate::common::{
    http_response, initialize_params, initialize_request, jsonrpc_request, mcp_tool_call,
    page_meta, page_text, schema_accepts, schema_accepts_strict, test_runtime_config,
    McpTestClient, MockHttpServer, TempStateDir,
};
use crate::pleb;

use pleb::crawl::{
    CrawlFailure, CrawlPage, CrawlResult, DiscoveredDocumentLeaf, DocumentLeafKind, MapResult,
    TraversalStopReason,
};
use pleb::extract::ExtractionScope;
use pleb::fetch::{
    BatchItemResult, ContentOutcome, FetchError, FetchMetadataOutput, FetchOutput,
    StagedAssetOutput,
};
use pleb::policy::BlockReason;
use pleb::search::{SearchResponse, SearchResult};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};

const OPERATIONS: [&str; 7] = [
    "fetch", "extract", "search", "crawl", "map", "status", "evidence",
];
const UNWRITABLE: &str = "/dev/null/unwritable";
const URL: &str = "https://example.com/manual";
const FINAL_URL: &str = "https://example.com/manual/";
const DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn fetch_schema_accepts_wire_limit_and_interrupted_errors() {
    let catalog = success(pleb(UNWRITABLE).args(["schema", "fetch"]).output().unwrap());
    let schema = &catalog["outputs"]["mcp_structured"];
    let batch = json!({
        "truncated": true,
        "items": [{
            "url": URL, "ok": false, "kind": "wire_limit", "exit_code": 1,
            "error": "final redirect URL exceeded MCP wire envelope budget"
        }]
    });
    assert!(schema_accepts(schema, schema, &batch), "{batch}");
    let schema = &catalog["errors"]["cli_error_envelope"];
    let interrupted = json!({"kind": "interrupted", "error": "interrupted", "exit_code": 130});
    assert!(
        schema_accepts(schema, schema, &interrupted),
        "{interrupted}"
    );
    let stats_error = json!({"kind": "stats_error", "error": "stats failed", "exit_code": 1});
    assert!(
        schema_accepts(schema, schema, &stats_error),
        "{stats_error}"
    );
    for kind in pleb::surface::CliRuntimeErrorKind::ERROR_KINDS {
        let envelope = json!({"kind": kind, "error": "runtime failure", "exit_code": 1});
        assert!(schema_accepts(schema, schema, &envelope), "{envelope}");
    }
}

#[test]
fn status_schema_accepts_every_credential_source_variant() {
    let catalog = success(
        pleb(UNWRITABLE)
            .args(["schema", "status"])
            .output()
            .unwrap(),
    );
    let root = &catalog["outputs"]["cli_json"];
    let source_schema = &root["$defs"]["CredentialSource"];
    for source in pleb::auth::CredentialSource::ALL {
        let serialized = serde_json::to_value(source).unwrap();
        assert!(
            schema_accepts(root, source_schema, &serialized),
            "CredentialSource schema rejected {serialized}: {source_schema}"
        );
    }
    let enum_values = source_schema["enum"].as_array().unwrap();
    assert_eq!(enum_values.len(), pleb::auth::CredentialSource::ALL.len());
    assert!(enum_values.contains(&json!("bundle")));
}

#[test]
fn mcp_structured_fetch_and_extract_schemas_accept_provenance_metadata() {
    let state = TempStateDir::new();
    let responses = mcp_exchange(
        state.path(),
        [
            (1, "initialize", initialize_params("2025-06-18")),
            (
                2,
                "tools/call",
                json!({
                    "name": "pleb_extract",
                    "arguments": {
                        "content_type": "text/html",
                        "content": "<html><head><title>Paper</title><meta name=\"author\" content=\"Ada Lovelace\"><meta property=\"article:published_time\" content=\"2026-06-12\"></head><body><main><h1>Paper</h1><p>Body paragraph with provenance metadata.</p></main></body></html>"
                    }
                }),
            ),
        ],
    );
    let extracted = &page_meta(&responses[1]["result"]);
    assert_eq!(extracted["author"], "Ada Lovelace");
    assert_eq!(extracted["published_date"], "2026-06-12");

    let catalog = schema_catalog();
    let extract_schema = &catalog["operations"]["extract"]["outputs"]["mcp_structured"];
    assert!(
        schema_accepts(extract_schema, extract_schema, extracted),
        "McpExtract schema rejected provenance metadata: {extracted}"
    );

    let fetch_schema = &catalog["operations"]["fetch"]["outputs"]["mcp_structured"];
    let mut single_fetch = extracted.clone();
    single_fetch["url"] = json!(URL);
    single_fetch["final_url"] = json!(FINAL_URL);
    single_fetch["status_code"] = json!(200);
    single_fetch["content_type"] = json!("text/html");
    single_fetch["strategy"] = json!("cronet");
    assert!(
        schema_accepts(fetch_schema, fetch_schema, &single_fetch),
        "McpFetch schema rejected provenance metadata: {single_fetch}"
    );
    let mut batch_item = single_fetch.clone();
    batch_item["ok"] = json!(true);
    let batch_fetch = json!({
        "truncated": false,
        "items": [batch_item]
    });
    assert!(
        schema_accepts(fetch_schema, fetch_schema, &batch_fetch),
        "McpFetchBatch schema rejected provenance item: {batch_fetch}"
    );
}

fn schema_catalog() -> Value {
    success(pleb(UNWRITABLE).arg("schema").output().unwrap())
}

#[test]
fn schema_cli_is_offline_and_deterministic() {
    let catalog = schema_catalog();
    assert_eq!(catalog["contract_version"], 2);
    assert_eq!(catalog["pleb_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        catalog["operations"].as_object().unwrap().len(),
        OPERATIONS.len()
    );
    for selector in [None, Some("all")].into_iter().chain(OPERATIONS.map(Some)) {
        let output = |json| {
            let mut command = pleb(UNWRITABLE);
            command.arg("schema").args(selector);
            if json {
                command.arg("--json");
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{selector:?}: {output:?}");
            assert!(output.stderr.is_empty());
            output.stdout
        };
        let bytes = output(false);
        assert_eq!(bytes, output(true));
        let selected: Value = serde_json::from_slice(&bytes).unwrap();
        match selector {
            None | Some("all") => assert_eq!(selected, catalog),
            Some(name) => {
                assert_eq!(selected["operation"], name);
                assert!(selected.get("operations").is_none());
                for field in ["contract_version", "pleb_version", "errors"] {
                    assert_eq!(selected[field], catalog[field]);
                }
                for field in ["tool", "mcp_input", "outputs"] {
                    assert_eq!(selected[field], catalog["operations"][name][field]);
                }
            }
        }
    }
    assert!(!Path::new(UNWRITABLE).exists());
    let state = TempStateDir::new();
    let unused_home = state.path().join("unused");
    success(
        pleb(&unused_home)
            .args(["schema", "status"])
            .output()
            .unwrap(),
    );
    assert!(!unused_home.exists());
}

fn invalid_operation() -> Value {
    let catalog = schema_catalog();
    let mut error = Value::Null;
    for args in [
        vec!["schema", "bad"],
        vec!["--state-dir", UNWRITABLE, "--timeout=5", "schema", "bad"],
    ] {
        let output = pleb(UNWRITABLE).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(6));
        assert!(output.stdout.is_empty());
        error = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["kind"], "invalid_input");
        assert!(error["hint"].is_string());
        assert_eq!(error["exit_code"], 6);
        let schema = &catalog["errors"]["cli_error_envelope"];
        assert!(schema_accepts(schema, schema, &error));
    }
    error
}

#[cfg(unix)]
#[test]
fn schema_stdout_failure_emits_json_error() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = pleb(UNWRITABLE)
        .arg("schema")
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["kind"], "io_error");
    assert_eq!(error["exit_code"], 1);
}

fn schema_references(schema: &Value, root: &Value, names: &mut std::collections::BTreeSet<String>) {
    match schema {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref") {
                let name = reference
                    .as_str()
                    .unwrap()
                    .strip_prefix("#/$defs/")
                    .unwrap();
                let definition = root["$defs"]
                    .get(name)
                    .unwrap_or_else(|| panic!("dangling {reference}"));
                if names.insert(name.into()) {
                    schema_references(definition, root, names);
                }
            }
            for (keyword, child) in object {
                if keyword != "$defs" {
                    schema_references(child, root, names);
                }
            }
        }
        Value::Array(items) => items
            .iter()
            .for_each(|item| schema_references(item, root, names)),
        _ => {}
    }
}

fn check_entry(label: &str, schema: &Value, valid: &[Value], invalid: &[Value]) {
    assert_eq!(schema["$schema"], DRAFT, "{label}");
    let mut references = std::collections::BTreeSet::new();
    schema_references(schema, schema, &mut references);
    assert!(
        schema["$defs"]
            .as_object()
            .unwrap()
            .keys()
            .eq(references.iter()),
        "{label}: unreachable definitions"
    );
    assert!(!valid.is_empty() && !invalid.is_empty());
    for instance in valid {
        assert!(
            schema_accepts(schema, schema, instance),
            "{label} rejected {instance}"
        );
        assert!(
            schema_accepts_strict(schema, schema, instance),
            "{label} strict-rejected {instance}"
        );
    }
    for instance in invalid {
        assert!(
            !schema_accepts_strict(schema, schema, instance),
            "{label} accepted {instance}"
        );
    }
}

#[test]
fn every_mcp_input_entry_accepts_and_rejects_canonical_arguments() {
    let catalog = schema_catalog();
    let operations = &catalog["operations"];
    check_entry(
        "fetch input",
        &operations["fetch"]["mcp_input"],
        &[
            json!({"url": URL, "stage_resources": ["r_01234567"]}),
            json!({"url": "http://localhost/", "sections": ["Install"], "offset": 10}),
            json!({"render": "cdp", "no_navigate": true}),
            json!({"render": "cdp", "no_navigate": true, "url": URL}),
            json!({"urls": [URL, FINAL_URL], "resources": "manifest", "max_bytes": 12000}),
            json!({"requests": [{"url": URL}], "no_navigate": false}),
            json!({"url": URL, "max_bytes": 500_000, "outline": false, "focus": "query", "offset": 0}),
            json!({"url": URL, "sections": ["Intro", "Install"], "resource_kinds": ["image"], "expected_sha256": "A".repeat(64)}),
            json!({"url": URL, "sections": []}),
            json!({"resources": "manifest", "requests": [
                {"url": URL, "outline": true},
                {"url": FINAL_URL, "sections": ["Intro", "Install"], "metadata_only": true, "resource_kinds": ["diagram"], "expected_sha256": "a".repeat(64)}
            ]}),
        ],
        &[
            json!({}),
            json!({"no_navigate": true, "url": URL}),
            json!({"render": "cdp", "no_navigate": true, "url": " "}),
            json!({"render": "cdp", "no_navigate": true, "source": "negotiate"}),
            json!({"render": "cdp", "no_navigate": true, "scroll": 1}),
            json!({"url": URL, "urls": [URL]}),
            json!({"urls": []}),
            json!({"urls": vec![URL; 11]}),
            json!({"urls": [URL], "render": "cef"}),
            json!({"urls": [URL], "render": "cdp"}),
            json!({"urls": [URL], "wait_for_selector": "main"}),
            json!({"urls": [URL], "resources": "all"}),
            json!({"urls": [URL], "stage_resources": ["r_01234567"]}),
            json!({"urls": [URL], "format": "axtree"}),
            json!({"urls": [URL], "expected_sha256": "a".repeat(64)}),
            json!({"requests": []}),
            json!({"requests": vec![json!({"url": URL}); 11]}),
            json!({"requests": [{"url": URL, "offset": 0}]}),
            json!({"requests": [{"url": URL, "storage_state": "secret.json"}]}),
            json!({"requests": [{"sections": ["Intro"]}]}),
            json!({"requests": [{"url": URL, "focus": "query"}], "format": "html"}),
            json!({"requests": [{"url": URL, "outline": true}], "format": "text"}),
            json!({"requests": [{"url": URL}], "offset": 0}),
            json!({"requests": [{"url": URL}], "sections": ["Intro"]}),
            json!({"requests": [{"url": URL}], "render": "cef"}),
            json!({"requests": [{"url": URL}], "render": "cdp"}),
            json!({"requests": [{"url": URL}], "wait_for_selector": "main"}),
            json!({"requests": [{"url": URL, "expected_sha256": "g".repeat(64)}]}),
            json!({"requests": [{"url": URL, "resource_kinds": ["video"]}]}),
            json!({"url": URL, "format": "html", "sections": [" "]}),
            json!({"url": URL, "sections": "Intro"}),
            json!({"url": URL, "sections": vec!["Intro"; 17]}),
            json!({"url": URL, "section": "Install"}),
            json!({"url": URL, "sections": ["Intro", "Install"], "offset": 1}),
            json!({"url": URL, "sections": ["Intro", "Install"], "outline": true}),
            json!({"url": URL, "sections": ["Intro", "Install"], "focus": "query"}),
            json!({"url": URL, "resource_kinds": "diagram"}),
            json!({"url": URL, "resource_kinds": ["video"]}),
            json!({"url": URL, "resource_kinds": vec!["diagram"; 7]}),
            json!({"url": URL, "expected_sha256": "f".repeat(63)}),
            json!({"url": URL, "format": "axtree", "render": "cef"}),
            json!({"url": "file:///tmp/manual.html"}),
            json!({"url": URL, "stage_resources": "r_01234567"}),
            json!({"url": URL, "scroll": 21}),
            json!({"url": URL, "format": "text", "sections": ["Install"]}),
            json!({"url": URL, "focus": "query", "offset": 1}),
            json!({"url": URL, "outline": true, "sections": ["Install"]}),
            json!({"url": URL, "outline": true, "focus": "query"}),
        ],
    );
    check_entry(
        "extract input",
        &operations["extract"]["mcp_input"],
        &[
            json!({"content": "<p>Text</p>", "outline": true}),
            json!({"content": "Text", "expected_sha256": "a".repeat(64)}),
            json!({"content": "Text", "sections": ["A", "B"], "resource_kinds": ["diagram"]}),
            json!({"artifact_path": "manual.pdf", "url": URL, "offset": 10, "sections": ["Intro"]}),
        ],
        &[
            json!({}),
            json!({"content": "", "artifact_path": "manual.pdf"}),
            json!({"artifact_path": " "}),
            json!({"content": "Text", "format": "axtree"}),
            json!({"content": "Text", "resources": "diagrams"}),
            json!({"content": "Text", "sections": ["Intro"], "focus": "query"}),
            json!({"content": "Text", "outline": true, "offset": 1}),
            json!({"content": "Text", "sections": ["A", " "]}),
            json!({"content": "Text", "resource_kinds": [null]}),
            json!({"content": "Text", "expected_sha256": "a".repeat(63)}),
        ],
    );
    check_entry(
        "search input",
        &operations["search"]["mcp_input"],
        &[json!({"query": "manual", "provider": "federated", "limit": 8})],
        &[
            json!({"query": " "}),
            json!({"query": "manual", "limit": 21}),
            json!({"query": "manual", "site": " "}),
        ],
    );
    check_entry(
        "crawl input",
        &operations["crawl"]["mcp_input"],
        &[json!({"url": URL, "depth": 0, "include_leaves": true})],
        &[
            json!({"url": URL, "depth": 6}),
            json!({"url": URL, "max_attempts": 0}),
            json!({"url": URL, "path_filter": " "}),
            json!({"url": URL, "focus": ""}),
        ],
    );
    check_entry(
        "map input",
        &operations["map"]["mcp_input"],
        &[json!({"url": URL, "limit": 5000, "no_sitemap": true})],
        &[
            json!({"url": URL, "limit": 5001}),
            json!({"url": URL, "max_attempts": 201}),
            json!({"url": URL, "path_filter": " "}),
        ],
    );
    check_entry(
        "status input",
        &operations["status"]["mcp_input"],
        &[json!({})],
        &[json!({"url": URL})],
    );
}

fn without(instance: &Value, key: &str) -> Value {
    let mut instance = instance.clone();
    instance.as_object_mut().unwrap().remove(key).unwrap();
    instance
}

fn serialized(instance: impl Serialize) -> Value {
    serde_json::to_value(instance).unwrap()
}

fn fetch_output() -> FetchOutput {
    FetchOutput {
        url: URL.into(),
        final_url: FINAL_URL.into(),
        representation_url: Some(format!("{FINAL_URL}index.md")),
        status_code: 200,
        content_type: None,
        title: Some("Manual".into()),
        author: Some("Ada Lovelace".into()),
        published_date: Some("2025-02-01".into()),
        content: "# Manual\n".into(),
        content_bytes: 9,
        strategy: "cronet".into(),
        content_outcome: ContentOutcome::Complete,
        acquired_sha256: "0".repeat(64),
        escalated: false,
        cached: true,
        truncated: true,
        next_offset: Some(9),
        slice_origin: Default::default(),
        feed_ends: None,
        pre_slice_sections: None,
        timing_ms: 1,
        warning: None,
        fragment_matched: None,
        omitted_fields: Vec::new(),
        focus_outcome: None,
        focus_section: None,
        find_result: None,
        resources: vec![],
        sections: vec![
            pleb::extract::SectionMatch {
                selector: "Manual".into(),
                matched: true,
                content_bytes: 9,
                truncated: true,
                delivered_ranges: Vec::new(),
                warning: None,
            },
            pleb::extract::SectionMatch {
                selector: "Missing".into(),
                matched: false,
                content_bytes: 0,
                truncated: false,
                delivered_ranges: Vec::new(),
                warning: Some("heading is absent".into()),
            },
        ],
        ui_gates: vec![],
        evidence: None,
        structure: None,
        history_projected_text_sha256: None,
        history_headings: Vec::new(),
        history_custody: Default::default(),
    }
}

fn mcp_responses(state: &Path) -> Vec<Value> {
    mcp_exchange(
        state,
        [
            (0, "initialize", initialize_params("2025-06-18")),
            (1, "tools/list", json!({})),
            (
                2,
                "tools/call",
                json!({"name": "pleb_status", "arguments": {}}),
            ),
            (
                3,
                "tools/call",
                json!({"name": "pleb_extract", "arguments": {
                    "content": "\u{0000}\u{0000}\u{0000}", "content_type": "image/png"
                }}),
            ),
            (
                4,
                "tools/call",
                json!({"name": "pleb_extract", "arguments": {
                    "content": "# Manual", "content_type": "text/markdown"
                }}),
            ),
        ],
    )
    .into_iter()
    .skip(1)
    .collect()
}

fn mcp_exchange(
    state: &Path,
    requests: impl IntoIterator<Item = (usize, &'static str, Value)>,
) -> Vec<Value> {
    let stdout = mcp_wire(
        pleb(state).args(["mcp", "--no-daemon"]),
        requests
            .into_iter()
            .map(|(id, method, params)| jsonrpc_request(id, method, params)),
    );
    let mut responses: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    responses.sort_by_key(|value| value["id"].as_u64());
    responses
}

fn mcp_wire(
    command: &mut std::process::Command,
    requests: impl IntoIterator<Item = Value>,
) -> String {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn malformed_initialize_keeps_structured_content_disabled() {
    let state = TempStateDir::new();
    let mut malformed = vec![Value::Null, json!([])];
    for field in ["protocolVersion", "capabilities", "clientInfo"] {
        let mut params = initialize_params("2025-06-18");
        params.as_object_mut().unwrap().remove(field);
        malformed.push(params);
    }
    for (field, value) in [
        ("protocolVersion", json!(12)),
        ("protocolVersion", json!("  ")),
        ("capabilities", json!([])),
        ("clientInfo", json!({"name": "  ", "version": "1.0"})),
        ("clientInfo", json!({"name": "test", "version": 1})),
    ] {
        let mut params = initialize_params("2025-06-18");
        params[field] = value;
        malformed.push(params);
    }
    let responses = mcp_exchange(
        state.path(),
        malformed.into_iter().enumerate().flat_map(|(i, params)| {
            [
                (2 * i, "initialize", params),
                (
                    2 * i + 1,
                    "tools/call",
                    json!({"name": "pleb_extract", "arguments": {
                        "content": "# Manual", "content_type": "text/markdown"
                    }}),
                ),
            ]
        }),
    );
    let (pairs, remainder) = responses.as_chunks::<2>();
    assert!(remainder.is_empty());
    for [initialize, extract] in pairs {
        assert_eq!(initialize["error"]["code"], -32602, "{initialize}");
        assert_eq!(extract["result"]["isError"], false);
        assert!(extract["result"].get("structuredContent").is_none());
    }
}

#[test]
fn tools_reject_unknown_arguments_and_accept_integral_numbers() {
    let state = TempStateDir::new();
    let unknown = [
        ("pleb_extract", "unexpected", json!({"content": "body"})),
        ("pleb_fetch", "unexpected", json!({"url": "invalid"})),
        ("pleb_search", "unexpected", json!({"query": "test"})),
        ("pleb_status", "unexpected", json!({})),
        ("pleb_crawl", "unexpected", json!({"url": "invalid"})),
        ("pleb_map", "unexpected", json!({"url": "invalid"})),
    ];
    let responses = mcp_exchange(state.path(), unknown.iter().enumerate().map(|(id, (name, key, args))| {
        let mut args = args.clone();
        args[*key] = json!("0".repeat(64));
        (id, "tools/call", json!({"name": name, "arguments": args}))
    }).chain([100.0, 1.5].into_iter().enumerate().map(|(i, max_bytes)| {
        (unknown.len() + i, "tools/call", json!({"name": "pleb_extract", "arguments": {
            "content": "# Manual", "content_type": "text/markdown", "max_bytes": max_bytes,
            "offset": 0.0
        }}))
    })));
    for (response, (name, key, _)) in responses.iter().zip(&unknown) {
        assert_eq!(response["error"]["code"], -32602);
        assert_eq!(
            response["error"]["message"],
            format!("unknown argument '{key}' for {name}")
        );
    }
    assert_eq!(responses[unknown.len()]["result"]["isError"], false);
    assert_eq!(responses[unknown.len() + 1]["error"]["code"], -32602);
}

#[test]
fn out_of_range_counts_are_rejected_on_both_surfaces() {
    let state = TempStateDir::new();
    let cases = [
        (
            vec!["search", "--limit", "50", "manual"],
            "pleb_search",
            json!({"query": "manual", "limit": 50}),
        ),
        (
            vec!["crawl", "--depth", "9", URL],
            "pleb_crawl",
            json!({"url": URL, "depth": 9}),
        ),
        (
            vec!["crawl", "--max-pages", "80", URL],
            "pleb_crawl",
            json!({"url": URL, "max_pages": 80}),
        ),
        (
            vec!["map", "--limit", "6000", URL],
            "pleb_map",
            json!({"url": URL, "limit": 6000}),
        ),
        (
            vec!["fetch", "--scroll", "21", URL],
            "pleb_fetch",
            json!({"url": URL, "scroll": 21}),
        ),
        (vec!["fetch", "--concurrency", "32", URL], "", json!({})),
    ];
    let responses = mcp_exchange(
        state.path(),
        cases
            .iter()
            .enumerate()
            .filter(|(_, (_, tool, _))| !tool.is_empty())
            .map(|(id, (_, tool, arguments))| {
                (
                    id,
                    "tools/call",
                    json!({"name": tool, "arguments": arguments}),
                )
            }),
    );
    for (command_line, _, _) in &cases {
        let output = pleb(state.path())
            .arg("--json")
            .args(command_line)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(6), "{command_line:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["kind"], "invalid_input", "{command_line:?}");
        assert!(
            error["error"].as_str().unwrap().contains("must be between"),
            "{error}"
        );
    }
    assert_eq!(responses.len(), 5);
    for response in responses {
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("must be between"),
            "{response}"
        );
    }
}

#[test]
fn negotiated_extract_uses_bounded_title_in_text_and_metadata() {
    let state = TempStateDir::new();
    let title = "T".repeat(70 * 1024);
    let responses = mcp_exchange(
        state.path(),
        [
            (0, "initialize", initialize_params("2025-06-18")),
            (
                1,
                "tools/call",
                json!({"name": "pleb_extract", "arguments": {
                    "content_type": "text/html", "metadata_only": true,
                    "content": format!("<html><head><title>{title}</title></head><body><p>Manual.</p></body></html>")
                }}),
            ),
        ],
    );
    let result = &responses[1]["result"];
    assert_eq!(result["isError"], false);
    let metadata = page_meta(result);
    assert!(metadata["title"].is_null());
    assert!(metadata["omitted_headers"].as_u64().unwrap() > 0);
    assert_eq!(page_text(result), "");
    assert!(!result.to_string().contains(&title));
}

#[test]
fn every_output_and_error_entry_validates_real_serialized_payloads() {
    let catalog = schema_catalog();
    let operations = &catalog["operations"];
    let fetch = &operations["fetch"]["outputs"];
    let output = fetch_output();
    let full = serialized(&output);
    let metadata = serialized(FetchMetadataOutput::from(&output));
    let success = serialized(BatchItemResult::from_result(URL, Ok(output.clone()), false));
    let metadata_success = serialized(BatchItemResult::from_result(URL, Ok(output.clone()), true));
    let failure = serialized(BatchItemResult::from_result(
        URL,
        Err(FetchError::Blocked {
            status: 403,
            url: URL.into(),
            reason: BlockReason::OriginForbidden,
            detail: "forbidden".into(),
        }),
        false,
    ));
    let digest_failure = serialized(BatchItemResult::from_result(
        URL,
        Err(FetchError::DigestMismatch {
            expected: "0".repeat(64),
            actual: "1".repeat(64),
        }),
        false,
    ));
    assert_eq!(digest_failure["kind"], "digest_mismatch");
    let digest_error = without(&without(&digest_failure, "url"), "ok");
    let mut invalid_digest_error = digest_error.clone();
    invalid_digest_error["exit_code"] = json!("1");
    let stage = serialized(StagedAssetOutput {
        url: URL.into(),
        final_url: FINAL_URL.into(),
        status_code: 200,
        content_type: None,
        byte_count: 100,
        acquired_sha256: "0".repeat(64),
        staged_path: "/tmp/artifacts/manual".into(),
        timing_ms: 1,
    });
    let mut empty_discovery = full.clone();
    empty_discovery["resources"] = json!([]);
    let mut invalid_match = full.clone();
    invalid_match["sections"][0]["matched"] = json!("true");
    let mut invalid_metadata_match = metadata.clone();
    invalid_metadata_match["sections"][0]["content_bytes"] = json!(-1);
    let mut invalid_batch_match = success.clone();
    invalid_batch_match["sections"][0] = without(&invalid_batch_match["sections"][0], "truncated");
    check_entry(
        "fetch",
        &fetch["cli_json"],
        std::slice::from_ref(&full),
        &[metadata.clone(), empty_discovery, invalid_match],
    );
    check_entry(
        "fetch metadata",
        &fetch["cli_metadata_json"],
        &[metadata],
        &[full, invalid_metadata_match],
    );
    check_entry(
        "batch",
        &fetch["cli_batch_json"],
        &[json!([success, failure])],
        &[json!([{"ok": false}])],
    );
    check_entry(
        "JSONL",
        &fetch["cli_jsonl_item"],
        &[
            success.clone(),
            metadata_success,
            failure.clone(),
            digest_failure.clone(),
            json!({"omitted":true,"index":4,"kind":"transport"}),
            json!({"omitted":true,"index":0,"ok":true,"truncated":true}),
        ],
        &[
            without(&success, "ok"),
            invalid_batch_match,
            json!({"omitted":true,"ok":false}),
        ],
    );
    check_entry(
        "stage",
        &fetch["cli_stage_json"],
        std::slice::from_ref(&stage),
        &[without(&stage, "staged_path")],
    );

    let state = TempStateDir::new();
    let input = state.path().join("manual.html");
    std::fs::write(&input, "<html><head><title>Manual</title></head><body><main><p>Manual content.</p></main></body></html>").unwrap();
    let extract = |args: &[&str]| {
        let result = pleb(state.path())
            .args(["extract", "--json"])
            .arg(&input)
            .args(args)
            .output()
            .unwrap();
        self::success(result)
    };
    let offline = extract(&[]);
    let offline_metadata = extract(&[
        "--url",
        URL,
        "--metadata-only",
        "--section",
        "A",
        "--section",
        "B",
    ]);
    assert!(offline.get("url").is_none() && offline.get("content").is_some());
    assert_eq!(offline_metadata["url"], URL);
    assert!(offline_metadata.get("content").is_none());
    let mut invalid_extract = offline_metadata.clone();
    invalid_extract["sections"][0]["warning"] = json!(false);

    // Wave 2: validate real serialized FetchOutput and ExtractOutput payloads with `find_result: Some(...)`.
    let mut fetch_with_find_absent = output.clone();
    fetch_with_find_absent.sections.clear();
    fetch_with_find_absent.truncated = false;
    fetch_with_find_absent.next_offset = None;
    fetch_with_find_absent.content =
        "No matches for \"missing_phrase\" (certified absent across complete clean document)."
            .into();
    fetch_with_find_absent.content_bytes = fetch_with_find_absent.content.len();
    fetch_with_find_absent.find_result = Some(pleb::extract::FindResult {
        digest: Some("0".repeat(64)),
        checked_scope: "clean".into(),
        complete: true,
        certified_absent: true,
        total_matches: 0,
        expanded: false,
        matches: Vec::new(),
        terms: Vec::new(),
    });
    let mut fetch_with_find_hits = output.clone();
    fetch_with_find_hits.sections.clear();
    fetch_with_find_hits.truncated = false;
    fetch_with_find_hits.next_offset = None;
    fetch_with_find_hits.find_result = Some(pleb::extract::FindResult {
        digest: Some("0".repeat(64)),
        checked_scope: "clean".into(),
        complete: true,
        certified_absent: false,
        total_matches: 1,
        expanded: true,
        matches: vec![pleb::extract::FindMatch {
            section: Some("Manual".into()),
            snippet: "Manual content.".into(),
        }],
        terms: vec![
            pleb::extract::FindTerm {
                query: "manual".into(),
                total_matches: 1,
                certified_absent: false,
                caution: None,
            },
            pleb::extract::FindTerm {
                query: "a|b".into(),
                total_matches: 0,
                certified_absent: false,
                caution: Some(pleb::extract::FindCaution::PatternSyntax),
            },
        ],
    });
    let fetch_find_absent_json = serialized(&fetch_with_find_absent);
    let fetch_find_hits_json = serialized(&fetch_with_find_hits);
    let mut invalid_fetch_find = fetch_find_hits_json.clone();
    invalid_fetch_find["find_result"]["matches"] = json!([]);
    check_entry(
        "fetch with find_result",
        &fetch["cli_json"],
        &[fetch_find_absent_json, fetch_find_hits_json],
        &[invalid_fetch_find],
    );

    let offline_find_hit = extract(&["--find", "Manual content"]);
    let offline_find_miss = extract(&["--find", "no_such_wave2_phrase"]);
    assert_eq!(offline_find_hit["find_result"]["total_matches"], 1);
    assert_eq!(offline_find_hit["find_result"]["expanded"], true);
    assert_eq!(offline_find_miss["find_result"]["total_matches"], 0);
    assert_eq!(offline_find_miss["find_result"]["certified_absent"], true);
    check_entry(
        "extract",
        &operations["extract"]["outputs"]["cli_json"],
        &[
            offline,
            offline_metadata,
            offline_find_hit,
            offline_find_miss,
        ],
        &[invalid_extract],
    );

    let search = serialized(SearchResponse {
        provider: "federated",
        providers_used: vec!["brave", "exa"],
        results: vec![SearchResult {
            title: "Manual".into(),
            url: URL.into(),
            snippet: "Manual".into(),
            published_date: Some("2026-06-12".into()),
            extra_snippets: vec!["Reference".into()],
            alternate_urls: vec![FINAL_URL.into()],
            is_image: false,
            note: None,
        }],
        timing_ms: 3,
        paced_ms: 2,
        collapsed_duplicates: 1,
        site_dropped_results: 0,
        fallback_from: vec![pleb::search::FallbackEntry::new(
            "tavily",
            pleb::search::FallbackReason::RateLimited,
        )],
        cached: false,
        estimated_credits: Some(2),
        surcharge_warning: None,
        warning: None,
        site_source: None,
        history_id: None,
    });
    let mut invalid_search = search.clone();
    invalid_search["results"][0]["snippet"] = json!(false);
    check_entry(
        "search",
        &operations["search"]["outputs"]["cli_json"],
        &[search],
        &[invalid_search],
    );
    let mut failure_with_snippet = failure.clone();
    failure_with_snippet["search_snippet"] = json!({
        "title": "Blocked Source",
        "snippet": "Preserved paid snippet",
        "published_date": "2026-06-12",
        "extra_snippets": ["More context"],
    });
    let mut failure_with_origin_verified_false = failure.clone();
    failure_with_origin_verified_false["search_snippet"] = json!({
        "title": "Blocked Source",
        "snippet": "Preserved paid snippet",
        "published_date": "2026-06-12",
        "extra_snippets": ["More context"],
        "origin_verified": false,
    });
    let search_read_v1 = json!({
        "provider": "brave",
        "items": [success.clone(), failure_with_snippet],
        "timing_ms": 12,
        "site_dropped_results": 1,
        "fallback_from": [{"provider": "searxng", "reason": "empty"}],
    });
    let search_read_v11 = json!({
        "provider": "brave",
        "items": [success.clone(), failure_with_origin_verified_false],
        "timing_ms": 12,
        "site_dropped_results": 1,
        "fallback_from": [{"provider": "searxng", "reason": "empty"}],
    });
    let mut invalid_search_read = search_read_v1.clone();
    invalid_search_read["items"][1]["search_snippet"] = json!({"title": "Missing snippet"});
    let mut invalid_origin_verified_true = search_read_v11.clone();
    invalid_origin_verified_true["items"][1]["search_snippet"]["origin_verified"] = json!(true);
    check_entry(
        "search read",
        &operations["search"]["outputs"]["cli_read_json"],
        &[search_read_v1, search_read_v11],
        &[invalid_search_read, invalid_origin_verified_true],
    );

    let leaf = DiscoveredDocumentLeaf {
        url: format!("{FINAL_URL}guide.pdf"),
        parent_url: FINAL_URL.into(),
        kind: DocumentLeafKind::Pdf,
        title: None,
        depth: 1,
    };
    let failed_page = CrawlFailure {
        url: format!("{FINAL_URL}missing"),
        depth: 1,
        kind: "http_error".into(),
        error: "404".into(),
        block_reason: Some(pleb::policy::BlockReason::CloudflareChallenge),
    };
    let crawl = serialized(CrawlResult {
        path_filter_hint: None,
        seed_final_origin: Some("https://example.com".into()),
        pages: vec![CrawlPage {
            url: FINAL_URL.into(),
            requested_url: Some(URL.into()),
            alias_urls: vec![URL.into()],
            representation_url: output.representation_url,
            content_type: output.content_type,
            title: None,
            content: output.content,
            content_bytes: output.content_bytes,
            depth: 0,
            status_code: output.status_code,
            strategy: output.strategy,
            content_outcome: output.content_outcome,
            cached: output.cached,
            truncated: output.truncated,
            next_offset: output.next_offset,
            feed_limit: None,
            feed_ends: None,
            slice_origin: Default::default(),
            acquired_sha256: output.acquired_sha256,
            warning: None,
            focus_outcome: None,
            focus_section: None,
        }],
        scope: ExtractionScope::Clean,
        failed_pages: vec![failed_page.clone()],
        document_leaves: vec![leaf.clone()],
        omitted_document_leaves: 1,
        urls_discovered: 4,
        pages_attempted: 2,
        sitemaps_fetched: 0,
        output_bytes: 9,
        remaining_frontier: 1,
        stop_reason: TraversalStopReason::AttemptLimitReached,
        timing_ms: 3,
    });
    assert_eq!(crawl["seed_final_origin"], "https://example.com");
    let mut invalid_crawl = crawl.clone();
    invalid_crawl["pages"][0]["url"] = json!(123);
    let mut invalid_seed_origin = crawl.clone();
    invalid_seed_origin["seed_final_origin"] = json!(123);
    check_entry(
        "crawl",
        &operations["crawl"]["outputs"]["cli_json"],
        &[without(&crawl, "seed_final_origin"), crawl],
        &[invalid_crawl, invalid_seed_origin],
    );

    let map = serialized(MapResult {
        prefix_counts: vec![pleb::crawl::PrefixCount {
            prefix: "/docs/".into(),
            count: 3,
        }],
        path_filter_hint: None,
        urls: vec![FINAL_URL.into()],
        timing_ms: 3,
        from_sitemap: 1,
        from_docs_index: 0,
        docs_index_format: None,
        pages_attempted: 2,
        sitemaps_fetched: 1,
        sitemap_total_matching: None,
        sitemap_incomplete: false,
        failed_pages: vec![failed_page],
        document_leaves: vec![leaf],
        omitted_document_leaves: 1,
        seed_final_origin: Some("https://example.com".into()),
        stop_reason: TraversalStopReason::FrontierExhausted,
    });
    check_entry(
        "map",
        &operations["map"]["outputs"]["cli_json"],
        std::slice::from_ref(&map),
        &[without(&map, "from_sitemap")],
    );

    let status = self::success(
        pleb(state.path())
            .args(["status", "--json"])
            .output()
            .unwrap(),
    );
    let responses = mcp_responses(state.path());
    let status_result = &responses[1]["result"];
    let error_result = &responses[2]["result"];
    assert_eq!(status_result["isError"], false);
    assert_eq!(error_result["isError"], true, "{error_result}");
    assert_eq!(responses[3]["result"]["isError"], false);
    let mcp_status = status_result["structuredContent"].clone();
    assert_eq!(mcp_status["daemon"], status["daemon"]);
    assert_eq!(mcp_status["pdf_sandbox"], status["pdf_sandbox"]);
    assert!(matches!(
        status["pdf_sandbox"]["worker_status"].as_str(),
        Some("confirmed" | "limited")
    ));
    assert!(status["pdf_sandbox"]["predicted_posture"].is_string());
    assert!(status["pdf_sandbox"]["kernel_enforced"].is_boolean());
    let mcp_error = error_result["structuredContent"].clone();
    check_entry(
        "status",
        &operations["status"]["outputs"]["cli_json"],
        std::slice::from_ref(&status),
        std::slice::from_ref(&mcp_status),
    );
    check_entry(
        "MCP status",
        &operations["status"]["outputs"]["mcp_status_json"],
        &[mcp_status],
        &[status],
    );

    let status_metadata = &status_result["structuredContent"];
    check_entry(
        "MCP structured status",
        &operations["status"]["outputs"]["mcp_structured"],
        std::slice::from_ref(status_metadata),
        &[
            without(status_metadata, "cef_renderer"),
            without(status_metadata, "daemon"),
        ],
    );
    let extracted = &page_meta(&responses[3]["result"]);
    let mut duplicate_body = extracted.clone();
    duplicate_body["content"] = json!("# Manual");
    check_entry(
        "MCP structured extract",
        &operations["extract"]["outputs"]["mcp_structured"],
        std::slice::from_ref(extracted),
        &[duplicate_body, without(extracted, "acquired_sha256")],
    );

    let errors = &catalog["errors"];
    assert_eq!(errors.as_object().unwrap().len(), 3);
    let cli_error = invalid_operation();
    check_entry(
        "CLI error",
        &errors["cli_error_envelope"],
        &[cli_error.clone(), digest_error],
        &[without(&cli_error, "kind"), invalid_digest_error],
    );
    check_entry(
        "MCP error",
        &errors["mcp_tool_error"],
        std::slice::from_ref(&mcp_error),
        &[without(&mcp_error, "hint")],
    );
    let mut invalid_failure = failure.clone();
    invalid_failure["ok"] = json!(true);
    check_entry(
        "batch failure",
        &errors["batch_item_failure"],
        &[failure, digest_failure],
        &[invalid_failure],
    );
    for (operation, count) in [
        ("fetch", 6),
        ("extract", 2),
        ("search", 3),
        ("crawl", 2),
        ("map", 2),
        ("status", 3),
        ("evidence", 12),
    ] {
        assert_eq!(
            operations[operation]["outputs"].as_object().unwrap().len(),
            count
        );
    }
}

/// Asserts that `listed` is `catalog` with only unconstraining members removed: descriptions
/// omitted or kept as first paragraphs on top-level parameters, `null`/`false`/empty
/// defaults, integer `format` annotations, the `null` member of optional types and enums,
/// `minLength: 1` beside a pattern requiring a non-whitespace character, `oneOf` string
/// constants spelled as a plain `enum`, and the catalog-only `allOf` conditionals.
fn assert_compacted(listed: &Value, catalog: &Value, top_level: bool, path: &str) {
    match (listed, catalog) {
        (Value::Object(listed), Value::Object(catalog)) => {
            let variants = catalog
                .get("oneOf")
                .and_then(Value::as_array)
                .map(|variants| {
                    variants
                        .iter()
                        .map(|variant| variant["const"].clone())
                        .collect::<Vec<_>>()
                });
            for (key, value) in listed {
                match key.as_str() {
                    "description" => {
                        assert!(top_level, "{path}: nested description");
                        let full = catalog[key].as_str().unwrap();
                        assert_eq!(
                            value.as_str().unwrap(),
                            full.split("\n\n").next().unwrap().trim_end_matches('.'),
                            "{path}"
                        );
                    }
                    "type" if catalog.get("type") != Some(value) => {
                        let nullable = json!([value, "null"]);
                        assert!(
                            catalog.get("type") == Some(&nullable)
                                || (variants.is_some() && value == "string"),
                            "{path}: type"
                        );
                    }
                    "enum" if catalog.get("enum").is_none() => {
                        assert_eq!(Some(value.as_array().unwrap()), variants.as_ref(), "{path}");
                    }
                    "enum" if catalog.get("enum") != Some(value) => {
                        let mut members = catalog["enum"].as_array().unwrap().clone();
                        members.retain(|member| {
                            !member.is_null() && !(path == "fetch.render" && member == "cdp")
                        });
                        assert_eq!(*value, Value::Array(members), "{path}: enum");
                    }
                    _ => assert_compacted(
                        value,
                        catalog.get(key).unwrap_or(&Value::Null),
                        false,
                        &format!("{path}.{key}"),
                    ),
                }
            }
            for (key, value) in catalog {
                if listed.contains_key(key) {
                    continue;
                }
                let removable = match key.as_str() {
                    "description" => true,
                    "default" => {
                        value.is_null()
                            || *value == json!(false)
                            || *value == json!(0)
                            || *value == json!([])
                            || *value == json!("auto")
                            || *value == json!("none")
                    }
                    "format" => value.as_str().is_some_and(|format| format.contains("int")),
                    "oneOf" => listed.contains_key("enum"),
                    "minLength" => {
                        (*value == json!(1)
                            && [json!(r"\S"), json!(r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S")]
                                .contains(&catalog["pattern"]))
                            || (*value == json!(64)
                                && catalog["pattern"] == json!(pleb::surface::SHA256_PATTERN))
                    }
                    "maxLength" => {
                        *value == json!(64)
                            && catalog["pattern"] == json!(pleb::surface::SHA256_PATTERN)
                    }
                    "allOf" => true,
                    _ => false,
                };
                assert!(removable, "{path}: listed schema drops '{key}'");
            }
        }
        (Value::Array(listed), Value::Array(catalog)) => {
            assert_eq!(listed.len(), catalog.len(), "{path}");
            for (index, (listed, catalog)) in listed.iter().zip(catalog).enumerate() {
                assert_compacted(listed, catalog, false, &format!("{path}[{index}]"));
            }
        }
        _ => assert_eq!(listed, catalog, "{path}"),
    }
}

// The cap applies to the complete response line, including the echoed JSON ID and LF.
fn checked_tools_list(profile: &str, cap: usize) -> Value {
    let state = TempStateDir::new();
    let max_id = json!("x".repeat(1022));
    let too_long = json!("x".repeat(1023));
    assert_eq!(max_id.to_string().len(), 1024);
    assert_eq!(too_long.to_string().len(), 1025);
    let ids = [json!(1), max_id];
    let stdout = mcp_wire(
        pleb(state.path()).args(["mcp", "--no-daemon", "--profile", profile]),
        ids.iter()
            .chain([&too_long])
            .map(|id| json!({"jsonrpc":"2.0", "id":id, "method":"tools/list"}))
            .chain([jsonrpc_request(3, "ping", json!({}))]),
    );
    let lines: Vec<_> = stdout.split_inclusive('\n').collect();
    assert_eq!(lines.len(), 4);
    assert!(lines.iter().all(|line| line.ends_with('\n')));
    let replies: Vec<Value> = lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (i, id) in ids.iter().enumerate() {
        let bytes = lines[i].len();
        assert!(
            bytes < cap,
            "{profile} tools/list response is {bytes} bytes (limit < {cap})"
        );
        eprintln!(
            "{profile} tools/list response with {}-byte ID: {bytes} bytes",
            id.to_string().len()
        );
        assert_eq!(replies[i]["id"], *id);
        assert_eq!(replies[i]["jsonrpc"], "2.0");
    }
    assert_eq!(replies[0]["result"], replies[1]["result"]);
    assert_eq!(replies[2].get("id"), Some(&Value::Null));
    assert_eq!(replies[2]["error"]["code"], -32600);
    assert_eq!(replies[3], json!({"jsonrpc":"2.0","id":3,"result":{}}));
    replies[1]["result"]["tools"].clone()
}

#[test]
fn core_catalog_fits_the_wire_budget_and_recovers_after_an_oversize_id() {
    let tools = checked_tools_list("core", 4096);
    let tools = tools.as_array().unwrap();
    assert_eq!(tools.len(), 3);
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert_eq!(
            tool["annotations"],
            json!({
                "readOnlyHint": true,
                "idempotentHint": true,
                "destructiveHint": false,
                "openWorldHint": name != "pleb_status",
            }),
            "every core profile tool ({name}) must advertise readOnlyHint=true"
        );
    }
}

#[test]
fn tools_list_matches_catalog_properties_without_privileged_or_future_inputs() {
    let catalog = schema_catalog();
    let state = TempStateDir::new();
    let init = mcp_wire(
        pleb(state.path()).args(["mcp", "--no-daemon"]),
        [initialize_request(1, "2025-06-18")],
    );
    let init: Value = serde_json::from_str(&init).unwrap();
    let instructions = init["result"]["instructions"].as_str().unwrap();
    for hint in [
        "--mcp-access",
        "read-only",
        "read-write",
        "cite:",
        "requests[]",
        "pleb_evidence",
        "focus",
        "find",
        "certified_absent",
        "search_onboarding",
        "Never ask for API keys",
    ] {
        assert!(
            instructions.contains(hint),
            "missing initialization guidance for {hint}"
        );
    }
    let listed = checked_tools_list("full", 12_288);
    let catalog_json = serde_json::to_string(&listed).unwrap();
    let catalog_bytes = catalog_json.len();
    assert!(catalog_bytes < 12_288, "catalog is {catalog_bytes} bytes");
    assert!(!catalog_json.contains("#/properties/"));
    let tools = listed.as_array().unwrap();
    assert_eq!(tools.len(), OPERATIONS.len());
    for name in OPERATIONS {
        let operation = &catalog["operations"][name];
        let input = &operation["mcp_input"];
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == operation["tool"])
            .unwrap();
        assert!(tool.get("outputSchema").is_none(), "{name}");
        assert_eq!(
            tool["annotations"],
            json!({
                "readOnlyHint": name != "evidence", "idempotentHint": name != "evidence",
                "destructiveHint": name == "evidence", "openWorldHint": !matches!(name,"status"|"extract")
            })
        );
        assert_eq!(tool.as_object().unwrap().len(), 4);
        if name == "evidence" {
            let bytes = serde_json::to_vec(tool).unwrap().len();
            assert!(bytes <= 1536, "evidence descriptor grew to {bytes} bytes");
            let properties = tool["inputSchema"]["properties"].as_object().unwrap();
            assert_eq!(properties.len(), 16);
            assert!(properties["action"]["enum"].is_array());
            assert!(properties
                .values()
                .all(|property| property["type"].is_string()));
            eprintln!(
                "evidence descriptor: {bytes} bytes, tools/list array: {catalog_bytes} bytes"
            );
        }
        let listed = &tool["inputSchema"];
        let properties = &listed["properties"];
        if name == "extract" {
            assert!(properties["content"].get("maxLength").is_none());
            assert_eq!(
                properties["content"]["description"],
                "Inline text, at most 1.5 MiB"
            );
        }
        for (key, property) in properties.as_object().unwrap() {
            assert!(
                property["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{name}.{key} requires a readable tools/list description"
            );
        }
        let canonical_properties = &input["properties"];
        assert!(
            properties
                .as_object()
                .unwrap()
                .keys()
                .eq(canonical_properties.as_object().unwrap().keys()),
            "{name}"
        );
        for (key, schema) in properties.as_object().unwrap() {
            assert!(
                schema["type"].is_string(),
                "{name}.{key} must declare a concrete JSON Schema type in tools/list: {schema}"
            );
            let canonical =
                if name == "evidence" && matches!(key.as_str(), "citation" | "left" | "right") {
                    json!({"type": "string","description":canonical_properties[key]["description"]})
                } else {
                    canonical_properties[key].clone()
                };
            assert_compacted(schema, &canonical, true, &format!("{name}.{key}"));
        }
        assert_eq!(listed.get("required"), input.get("required"), "{name}");
        if name == "fetch" {
            assert_eq!(
                properties["requests"]["items"]["additionalProperties"],
                false
            );
            for request in [
                json!({"url": URL, "max_bytes": 1, "sections": ["Manual"],
                    "metadata_only": true, "expected_sha256": "0".repeat(64), "resource_kinds": ["diagram"]}),
                json!({"url": URL, "focus": "search"}),
                json!({"url": URL, "outline": true}),
            ] {
                let valid = json!({"requests": [request]});
                assert!(schema_accepts(listed, listed, &valid));
                assert!(schema_accepts(input, input, &valid));
            }
            for (key, value) in [
                ("url", json!("file:///tmp/manual")),
                ("max_bytes", json!(0)),
                ("sections", json!([" "])),
                ("section", json!("Manual")),
                ("metadata_only", json!("true")),
                ("expected_sha256", json!("not a digest")),
                ("resource_kinds", json!(["unknown"])),
                ("focus", json!(5)),
                ("outline", json!("true")),
                ("proxy", json!("http://example.com")),
            ] {
                let mut request = json!({"url": URL});
                request[key] = value;
                let invalid = json!({"requests": [request]});
                assert!(!schema_accepts(listed, listed, &invalid), "{key}");
                assert!(!schema_accepts(input, input, &invalid), "{key}");
            }
        }
        for (parameter, schema) in canonical_properties.as_object().unwrap() {
            assert!(
                schema["description"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{name}.{parameter} requires a catalog description"
            );
        }
        for field in ["storage_state", "cookie_domain", "output_dir", "stage"] {
            assert!(input["properties"].get(field).is_none(), "{name}: {field}");
        }
        for field in ["sections", "resource_kinds"] {
            assert_eq!(
                input["properties"].get(field).is_some(),
                matches!(name, "fetch" | "extract"),
                "{name}: {field}"
            );
        }
        assert_eq!(
            input["properties"].get("requests").is_some(),
            name == "fetch"
        );
        assert_eq!(
            input["properties"].get("expected_sha256").is_some(),
            matches!(name, "fetch" | "extract" | "evidence")
        );
        if let Some(formats) = input["properties"]["format"]["enum"].as_array() {
            assert!(!formats.contains(&json!("raw")), "{name}");
        }
        assert_eq!(
            operation["outputs"]["mcp_structured"]["$schema"], DRAFT,
            "{name}"
        );
    }
}

#[tokio::test]
async fn negotiated_network_tools_match_their_standalone_schemas() {
    use tokio::io::AsyncWriteExt;
    let catalog = schema_catalog();
    let operations = &catalog["operations"];
    let state = TempStateDir::new();
    let body = r#"<main><h1>Manual</h1><h2>A</h2><p>First section.</p>
        <figure><img src="/diagram.png" alt="System diagram"></figure>
        <h2>B</h2><p>Second section.</p>
        <form toolname="catalog" tooldescription="Read the catalog"><input name="query"></form>
        <button aria-expanded="false" aria-controls="notes">Notes</button><div id="notes" hidden><p>Additional notes.</p></div>
        <a href="/doc.pdf">Download the manual</a></main>"#;
    let server = MockHttpServer::spawn(move |req| {
        if req.path.starts_with("/search?") {
            let search_body = json!({
                "results": [{"title": "Manual", "url": format!("{}/manual", req.base_url), "content": "Search snippet"}]
            })
            .to_string();
            http_response("200 OK", "application/json", &[], search_body.as_bytes())
        } else {
            http_response("200 OK", "text/html", &[], body.as_bytes())
        }
    })
    .await;
    let origin = server.base_url().to_string();

    let mut cfg = test_runtime_config(state.path());
    cfg.allow_local_mcp_batch_for_tests = true;
    cfg.cef_renderer_executable = None;
    let mut mcp = McpTestClient::spawn_io(std::sync::Arc::new(
        pleb::context::RuntimeContext::new(cfg).unwrap(),
    ));
    let url = server.url("/manual");
    let initialize = initialize_request(0, "2025-06-18");
    let initialized = mcp.send(&initialize).await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    let mut fetch_instances = Vec::new();
    let mut invalid_fetch = Vec::new();
    for (name, args, missing) in [
        (
            "fetch",
            json!({"url": url, "render": "cronet"}),
            "acquired_sha256",
        ),
        (
            "fetch",
            json!({"render": "cronet", "requests": [
                {"url": url, "sections": ["A", "B"]},
                {"url": url, "expected_sha256": "0".repeat(64)}
            ]}),
            "items",
        ),
        (
            "crawl",
            json!({"url": url, "depth": 0, "robots": "ignore"}),
            "pages",
        ),
        (
            "map",
            json!({"url": url, "no_sitemap": true, "robots": "ignore"}),
            "urls",
        ),
    ] {
        let response = mcp.call_tool(1, &format!("pleb_{name}"), args).await;
        assert_eq!(response["result"]["isError"], false, "{response}");
        let structured = &if name == "map" {
            response["result"]["structuredContent"].clone()
        } else {
            page_meta(&response["result"])
        };
        let invalid = without(structured, missing);
        let schema = &operations[name]["outputs"]["mcp_structured"];
        if name == "fetch" {
            if missing == "items" {
                let items = structured["items"].as_array().unwrap();
                for key in ["resources", "ui_gates", "sections"] {
                    assert!(
                        !items[0][key].as_array().unwrap().is_empty(),
                        "{key}: {response}"
                    );
                }
                assert_eq!(
                    items[0]["acquired_sha256"],
                    pleb::fetch::sha256_hex(body.as_bytes())
                );
                assert_eq!(items[1]["kind"], "digest_mismatch");
                assert_eq!(items[1]["ok"], false);
                let mut invalid_failure = structured.clone();
                invalid_failure["items"][1]["exit_code"] = json!(0);
                invalid_fetch.push(invalid_failure);
            }
            fetch_instances.push(structured.clone());
            invalid_fetch.push(invalid);
        } else {
            check_entry(name, schema, std::slice::from_ref(structured), &[invalid]);
        }
    }
    check_entry(
        "MCP structured fetch",
        &operations["fetch"]["outputs"]["mcp_structured"],
        &fetch_instances,
        &invalid_fetch,
    );
    mcp.shutdown().await.unwrap();

    let mut command = pleb(state.path());
    command
        .args(["mcp", "--no-daemon"])
        .env("SEARXNG_URL", &origin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .unwrap();
    for (id, urls_only) in [(1, true), (2, false)] {
        let request = mcp_tool_call(
            id,
            "pleb_search",
            json!({"query": "manual", "provider": "searxng", "urls_only": urls_only}),
        );
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for line in String::from_utf8(output.stdout).unwrap().lines().skip(1) {
        let response: Value = serde_json::from_str(line).unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");
        let structured = &response["result"]["structuredContent"];
        let mut mixed = structured.clone();
        if structured.get("urls").is_some() {
            mixed["results"] = json!([]);
            assert!(!structured.to_string().contains("Search snippet"));
        } else {
            mixed["urls"] = json!([]);
        }
        valid.push(structured.clone());
        invalid.push(mixed);
    }
    assert_eq!(valid.len(), 2);
    check_entry(
        "MCP structured search",
        &operations["search"]["outputs"]["mcp_structured"],
        &valid,
        &invalid,
    );
    drop(server);
}

/// Docs/16 gate 1: omitted options take the same value on both surfaces, and every
/// command-line default equals the MCP catalog `default`.
#[test]
fn omitted_options_default_identically_on_both_surfaces() {
    use clap::{CommandFactory, Parser};
    use pleb::arguments::extract::ExtractArguments;
    use pleb::arguments::fetch::FetchArguments;
    use pleb::arguments::parse_group;
    use pleb::arguments::search::SearchArguments;
    use pleb::arguments::traversal::{CrawlArguments, MapArguments};
    use pleb::cli::{Cli, Command};

    let parse = |line: &[&str]| {
        Cli::try_parse_from(std::iter::once("pleb").chain(line.iter().copied()))
            .unwrap()
            .command
    };
    let arguments = |value: Value| value.as_object().unwrap().clone();
    let Command::Fetch { arguments: cli, .. } = parse(&["fetch", URL]) else {
        unreachable!("fetch parses into Command::Fetch")
    };
    assert_eq!(
        cli,
        FetchArguments::from_map(&arguments(json!({}))).unwrap()
    );
    let Command::Extract { arguments: cli, .. } = parse(&["extract"]) else {
        unreachable!("extract parses into Command::Extract")
    };
    assert_eq!(
        cli,
        ExtractArguments::from_map(&arguments(json!({}))).unwrap()
    );
    let Command::Search { arguments: cli, .. } = parse(&["search", "manual"]) else {
        unreachable!("search parses into Command::Search")
    };
    let mcp: SearchArguments = parse_group(&arguments(json!({"query": "manual"}))).unwrap();
    assert_eq!(cli, mcp);
    let Command::Crawl { arguments: cli, .. } = parse(&["crawl", URL]) else {
        unreachable!("crawl parses into Command::Crawl")
    };
    let mcp: CrawlArguments = parse_group(&arguments(json!({"url": URL}))).unwrap();
    assert_eq!(cli, mcp);
    let Command::Map { arguments: cli, .. } = parse(&["map", URL]) else {
        unreachable!("map parses into Command::Map")
    };
    let mcp: MapArguments = parse_group(&arguments(json!({"url": URL}))).unwrap();
    assert_eq!(cli, mcp);

    let catalog = schema_catalog();
    let mut command = Cli::command();
    // Building fills in implied defaults such as `false` for boolean flags.
    command.build();
    let mut compared = 0;
    for operation in ["fetch", "extract", "search", "crawl", "map"] {
        let subcommand = command.find_subcommand(operation).unwrap();
        let properties = catalog["operations"][operation]["mcp_input"]["properties"]
            .as_object()
            .unwrap();
        for (name, property) in properties {
            let Some(argument) = subcommand
                .get_arguments()
                .find(|argument| argument.get_id() == name.as_str())
            else {
                continue;
            };
            let command_line: Vec<String> = argument
                .get_default_values()
                .iter()
                .map(|value| value.to_string_lossy().into_owned())
                .collect();
            let catalog_default = match property.get("default") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) if items.is_empty() => Vec::new(),
                Some(Value::String(text)) => vec![text.clone()],
                Some(other) => vec![other.to_string()],
            };
            assert_eq!(command_line, catalog_default, "{operation}.{name}");
            compared += 1;
        }
    }
    let evidence = command.find_subcommand("evidence").unwrap();
    let properties = &catalog["operations"]["evidence"]["mcp_input"]["properties"];
    for (action, field) in [
        ("read", "offset"),
        ("read", "verify_blob"),
        ("search", "limit"),
        ("diff", "reextract"),
    ] {
        let argument = evidence
            .find_subcommand(action)
            .unwrap()
            .get_arguments()
            .find(|argument| argument.get_id() == field)
            .unwrap();
        assert_eq!(
            argument.get_default_values(),
            &[properties[field]["default"].to_string()]
        );
    }
    assert!(compared >= 60, "compared only {compared} parameters");
}

/// Docs/16 gate 2: every option enum spells each variant identically in clap, serde and
/// the schema, and every catalog enum lists exactly the command-line possible values.
#[test]
fn option_enums_spell_variants_identically_everywhere() {
    use clap::{CommandFactory, ValueEnum};
    use pleb::extract::{ExtractionScope, OutputFormat, ResourceKind, RevealPolicy};
    use pleb::policy::{RenderMode, ResourceListing, ResourcePolicy, RobotsPolicy, SourceMode};
    use pleb::search::{Freshness, SearchMode, SearchProvider};

    fn members(schema: &Value) -> Vec<Value> {
        let members = match (schema.get("enum"), schema.get("oneOf")) {
            (Some(Value::Array(members)), _) => members.clone(),
            (None, Some(Value::Array(variants))) => variants
                .iter()
                .map(|variant| variant["const"].clone())
                .collect(),
            _ => Vec::new(),
        };
        members
            .into_iter()
            .filter(|member| !member.is_null())
            .collect()
    }
    fn spellings<T: ValueEnum + Serialize + schemars::JsonSchema>() {
        let command_line: Vec<Value> = T::value_variants()
            .iter()
            .map(|variant| json!(variant.to_possible_value().unwrap().get_name()))
            .collect();
        let serde: Vec<Value> = T::value_variants()
            .iter()
            .map(|variant| serde_json::to_value(variant).unwrap())
            .collect();
        let schema = members(&pleb::arguments::catalog_input_schema::<T>());
        let name = std::any::type_name::<T>();
        assert_eq!(command_line, serde, "{name}");
        assert_eq!(command_line, schema, "{name}");
    }
    spellings::<OutputFormat>();
    spellings::<ExtractionScope>();
    spellings::<RevealPolicy>();
    spellings::<RenderMode>();
    spellings::<SourceMode>();
    spellings::<RobotsPolicy>();
    spellings::<ResourcePolicy>();
    spellings::<ResourceListing>();
    spellings::<ResourceKind>();
    spellings::<SearchProvider>();
    spellings::<SearchMode>();
    spellings::<Freshness>();
    spellings::<pleb::mcp::EvidenceActionKind>();

    let command = pleb::cli::Cli::command();
    let cli_evidence = command.find_subcommand("evidence").unwrap();
    let cli_actions: Vec<_> = cli_evidence
        .get_subcommands()
        .map(|command| json!(command.get_name()))
        .filter(|action| {
            action != "init" && action != "import" && action != "verify" && action != "recover"
        })
        .collect();
    let catalog = schema_catalog();
    assert_eq!(
        cli_actions,
        members(&catalog["operations"]["evidence"]["mcp_input"]["properties"]["action"])
    );

    let mut compared = 0;
    for operation in ["fetch", "extract", "search", "crawl", "map"] {
        let subcommand = command.find_subcommand(operation).unwrap();
        let properties = catalog["operations"][operation]["mcp_input"]["properties"]
            .as_object()
            .unwrap();
        for (name, property) in properties {
            let schema = members(property.get("items").unwrap_or(property));
            if schema.is_empty() {
                continue;
            }
            let argument = subcommand
                .get_arguments()
                .find(|argument| argument.get_id() == name.as_str())
                .unwrap_or_else(|| panic!("pleb {operation} lacks a flag for {name}"));
            let command_line: Vec<Value> = argument
                .get_possible_values()
                .iter()
                .filter(|value| !value.is_hide_set())
                .map(|value| json!(value.get_name()))
                .collect();
            assert_eq!(command_line, schema, "{operation}.{name}");
            compared += 1;
        }
    }
    assert!(compared >= 20, "compared only {compared} enum parameters");
}

fn extra_field(instance: &Value) -> Value {
    let mut invalid = instance.clone();
    invalid["unexpected"] = json!(true);
    invalid
}

fn evidence_schema() -> Value {
    success(
        pleb(UNWRITABLE)
            .args(["schema", "evidence"])
            .output()
            .unwrap(),
    )
}

fn check_evidence_output(catalog: &Value, name: &str, output: &Value) {
    check_entry(
        name,
        &catalog["outputs"][name],
        std::slice::from_ref(output),
        &[extra_field(output)],
    );
}

fn check_evidence_search_output(catalog: &Value, name: &str, output: &Value) {
    let hit = &output["matches"][0];
    let snippet_citation = hit["snippet_citation"].as_str().unwrap();
    assert!(!hit["snippet"].as_str().unwrap().is_empty());

    let mut trimmed = output.clone();
    trimmed["matches"][0]["snippet"] = json!("");
    trimmed["matches"][0]["snippet_citation"] = Value::Null;
    let mut missing = output.clone();
    missing["matches"][0]
        .as_object_mut()
        .unwrap()
        .remove("snippet_citation");
    let mut invalid = vec![missing];
    for citation in [
        "malformed".to_owned(),
        "cite:audit/ev_0123456789abcdef#sec:0".to_owned(),
        format!("{snippet_citation}\n"),
    ] {
        let mut malformed = output.clone();
        malformed["matches"][0]["snippet_citation"] = json!(citation);
        invalid.push(malformed);
    }
    check_entry(
        name,
        &catalog["outputs"][name],
        &[output.clone(), trimmed],
        &invalid,
    );
}

#[test]
fn evidence_input_constraints_agree_with_rpc_validation() {
    let state = TempStateDir::new();
    let catalog = evidence_schema();
    let properties = &catalog["mcp_input"]["properties"];
    assert_eq!(properties["limit"]["type"], "integer");
    assert_eq!(properties["limit"]["default"], 8);
    assert_eq!(properties["offset"]["type"], "integer");
    assert_eq!(properties["offset"]["default"], 0);
    let citation = "cite:audit/ev_0123456789abcdef#doc@0..5";
    let reference = "audit/ev_0123456789abcdef";
    let valid = [
        json!({"action": "read", "citation":"cite:audit/ev_0123456789abcdef#doc","structure":"tables"}),
        json!({"action": "read", "citation":"cite:audit/ev_0123456789abcdef#doc","offset":0,"structure":"1:2"}),
        json!({"action":"outline","collection":"audit","snapshot_id":"ev_0123456789abcdef","offset":1,"limit":5}),
        json!({"action": "capture", "collection": "audit", "url": URL, "expected_sha256": "0".repeat(64), "max_collection_bytes": 1024, "verify_blob": false, "reextract": false}),
        json!({"action": "read", "citation": citation, "offset": 0, "max_bytes": 5, "verify_blob": true}),
        json!({"action": "search", "collection": "audit", "query": "term", "limit": 8, "max_bytes": 5}),
        json!({"action": "diff", "left": citation, "right": citation, "reextract": true}),
        json!({"action": "diff", "left": reference, "right": reference, "max_bytes": 5}),
        json!({"action": "diff", "collection": "audit", "url": URL}),
        json!({"action": "list"}),
        json!({"action": "list", "collection": "audit"}),
        json!({"action": "delete", "collection": "audit", "snapshot_id": "ev_0123456789abcdef"}),
    ];
    // The regex validates address syntax. Runtime additionally validates the
    // numeric relationship between the endpoints.
    let reversed = json!({"action": "read", "citation": "cite:audit/ev_0123456789abcdef#doc@2..1"});
    assert!(schema_accepts(
        &catalog["mcp_input"],
        &catalog["mcp_input"],
        &reversed
    ));
    let mut invalid = vec![
        json!({}),
        json!({"action": "import"}),
        json!({"action":"outline","collection":"audit"}),
        json!({"action":"outline","snapshot_id":"ev_0123456789abcdef"}),
        json!({"action": "read", "citation": "bad"}),
        json!({"action": "read", "citation": citation, "offset": -1}),
        json!({"action": "read", "citation": citation, "structure":"tables"}),
        json!({"action": "read", "citation":"cite:audit/ev_0123456789abcdef#doc","offset":1,"structure":"tables"}),
        json!({"action": "read", "citation":"cite:audit/ev_0123456789abcdef#sec:1","structure":"1:2"}),
        json!({"action": "read", "citation":"cite:audit/ev_0123456789abcdef#doc","structure":"0:1"}),
        json!({"action": "list", "structure":"tables"}),
        json!({"action": "read", "citation": citation, "max_bytes": 0}),
        json!({"action": "search", "collection": "audit", "query": " ", "limit": 51}),
        json!({"action": "capture", "collection": "Audit", "url": URL}),
        json!({"action": "capture", "collection": "audit", "url": "file:///tmp/attestation"}),
        json!({"action": "capture", "collection": "audit", "url": URL, "expected_sha256": "bad"}),
        json!({"action": "diff", "left": reference, "right": citation}),
        json!({"action": "diff", "left": citation, "right": citation, "collection": "audit"}),
        json!({"action": "delete", "collection": "audit"}),
        json!({"action": "delete", "collection": "audit", "snapshot_id": "bad"}),
        json!({"action": "delete", "collection": "audit", "snapshot_id": "ev_0123456789abcdef", "all": true}),
        json!({"action": "list", "offset": []}),
        json!({"action": "list", "left": null}),
        json!({"action": "recover", "collection": "audit"}),
        json!({"action": "verify", "collection": "audit"}),
        json!({"action": "list", "verify_blob": true}),
        json!({"action": "list", "verify_blob": false}),
        json!({"action": "capture", "collection": "audit", "url": URL, "reextract": true}),
        json!({"action": "read", "citation": null}),
        json!({"action": "read", "citation": []}),
        json!({"action": "capture", "collection": "audit", "url": URL, "verify_blob": null}),
        json!({"action": "capture", "collection": "audit", "url": URL, "reextract": []}),
    ];
    for key in [
        "all",
        "mcp_access",
        "allow_mcp_exposure",
        "source",
        "content_type",
        "unknown",
    ] {
        let mut arguments = json!({"action": "list"});
        arguments[key] = Value::Null;
        invalid.push(arguments);
    }
    check_entry("evidence input", &catalog["mcp_input"], &valid, &invalid);
    invalid.push(reversed);
    let responses = mcp_exchange(
        state.path(),
        invalid.iter().enumerate().map(|(id, arguments)| {
            (
                id,
                "tools/call",
                json!({"name": "pleb_evidence", "arguments": arguments}),
            )
        }),
    );
    assert_eq!(responses.len(), invalid.len());
    for (response, arguments) in responses.iter().zip(invalid) {
        assert_eq!(response["error"]["code"], -32602, "{arguments}: {response}");
    }
    assert!(!state.path().join("evidence").exists());
}

#[test]
fn offline_evidence_outputs_validate_against_their_schema() {
    let state = TempStateDir::new();
    let catalog = evidence_schema();
    let cli = |arguments: &[&str]| {
        success(
            pleb(state.path())
                .args(["evidence", "--json"])
                .args(arguments)
                .output()
                .unwrap(),
        )
    };
    let initialized = cli(&["init", "audit", "--mcp-access", "read-write"]);
    check_evidence_output(&catalog, "cli_init_json", &initialized);

    let path = state.path().join("manual.md");
    let import = |text: &str| {
        std::fs::write(&path, text).unwrap();
        cli(&[
            "import",
            "audit",
            path.to_str().unwrap(),
            "--allow-mcp-exposure",
            "--url",
            URL,
        ])
    };
    let first = import("# Manual\n\nCafé latency was stable.\n");
    let second = import("# Manual\n\nCafé latency improved.\n");
    check_evidence_output(&catalog, "cli_import_json", &first);

    let citation = first["citation"].as_str().unwrap();
    let other = second["citation"].as_str().unwrap();
    let id = first["snapshot_id"].as_str().unwrap();
    let outline = cli(&[
        "outline",
        &format!("audit/{id}"),
        "--offset",
        "0",
        "--limit",
        "1",
    ]);
    check_evidence_output(&catalog, "cli_outline_json", &outline);
    assert_eq!(
        outline["units"][0]["citation"],
        first["units"][0]["citation"]
    );
    let read = cli(&["read", citation, "--verify-blob"]);
    let mut nested_extra = read.clone();
    nested_extra["provenance"]["unexpected"] = json!(true);
    check_entry(
        "cli_read_json",
        &catalog["outputs"]["cli_read_json"],
        &[read],
        &[nested_extra],
    );
    let search = cli(&["search", "audit", "latency"]);
    check_evidence_search_output(&catalog, "cli_search_json", &search);
    for (name, output) in [
        ("cli_diff_json", cli(&["diff", citation, other])),
        (
            "cli_diff_json",
            cli(&["diff", "--collection", "audit", "--url", URL]),
        ),
        ("cli_list_json", cli(&["list"])),
        ("cli_list_json", cli(&["list", "audit"])),
        ("cli_recover_json", cli(&["recover", "audit"])),
        ("cli_verify_json", cli(&["verify", "audit"])),
    ] {
        if name == "cli_diff_json" {
            assert_eq!(output["truncated"], false);
            assert_eq!(output.get("recommended_max_bytes"), Some(&Value::Null));
            check_entry(
                name,
                &catalog["outputs"][name],
                std::slice::from_ref(&output),
                &[
                    without(&output, "truncated"),
                    without(&output, "recommended_max_bytes"),
                ],
            );
        }
        check_evidence_output(&catalog, name, &output);
    }
    let work_left = import(&format!(
        "# Work\n\n{}middle\n{}",
        "a\n".repeat(400),
        "c\n".repeat(400)
    ));
    let work_right = import(&format!(
        "# Work\n\n{}middle\n{}",
        "b\n".repeat(400),
        "d\n".repeat(400)
    ));
    // One changed unit exceeds the wire cap in both comparison modes.
    let big_left = import(&format!("# Large\n\n{}\n", "a".repeat(140_000)));
    let big_right = import(&format!("# Large\n\n{}\n", "b".repeat(140_000)));
    for passage in [true, false] {
        let operand = |row: &Value| {
            if passage {
                row["citation"].as_str().unwrap().to_owned()
            } else {
                format!("audit/{}", row["snapshot_id"].as_str().unwrap())
            }
        };
        let work = cli(&["diff", &operand(&work_left), &operand(&work_right)]);
        assert_eq!(work["truncated"], true);
        assert!(work["recommended_max_bytes"].is_null());
        let unit = if passage {
            &work
        } else {
            &work["changed_units"][0]
        };
        assert_eq!(unit["line_diff_skipped"], "edit_work");
        check_evidence_output(&catalog, "cli_diff_json", &work);
        let (left, right) = (operand(&big_left), operand(&big_right));
        let clipped = cli(&["diff", &left, &right, "--max-bytes", "128"]);
        assert_eq!(clipped["truncated"], true);
        assert!(clipped["recommended_max_bytes"].as_u64().unwrap() > 128);
        check_evidence_output(&catalog, "cli_diff_json", &clipped);
        let responses = mcp_exchange(
            state.path(),
            [
                (0, "initialize", initialize_params("2025-06-18")),
                (
                    1,
                    "tools/call",
                    json!({"name":"pleb_evidence","arguments":{"action":"diff","left":left,"right":right,"max_bytes":500000}}),
                ),
            ],
        );
        let wire = &responses[1]["result"]["structuredContent"];
        assert_eq!(wire["truncated"], true, "{}", responses[1]["error"]);
        assert_eq!(wire["recommended_max_bytes"], Value::Null);
        if passage {
            assert_eq!(wire["line_diff_truncated"], true);
            assert!(wire["omitted_line_diff_bytes"].as_u64().unwrap() > 0);
        } else {
            assert_eq!(wire["omitted_units"], 1);
        }
        check_evidence_output(&catalog, "mcp_structured", wire);
    }
    let requests = [
        json!({"action":"outline","collection":"audit","snapshot_id":id,"offset":0,"limit":1}),
        json!({"action": "read", "citation": citation, "verify_blob": true, "max_bytes": 6}),
        json!({"action": "search", "collection": "audit", "query": "latency"}),
        json!({"action": "diff", "left": citation, "right": other}),
        json!({"action": "diff", "collection": "audit", "url": URL, "reextract": true}),
        json!({"action": "list"}),
        json!({"action": "list", "collection": "audit"}),
        json!({"action": "delete", "collection": "audit", "snapshot_id": id}),
        json!({"action": "read", "citation": citation}),
    ];
    let responses = mcp_exchange(
        state.path(),
        std::iter::once((0, "initialize", initialize_params("2025-06-18"))).chain(
            requests.iter().enumerate().map(|(index, arguments)| {
                (
                    index + 1,
                    "tools/call",
                    json!({"name": "pleb_evidence", "arguments": arguments}),
                )
            }),
        ),
    );
    assert_eq!(responses.len(), requests.len() + 1);
    let by_id: std::collections::BTreeMap<u64, &Value> = responses[1..]
        .iter()
        .map(|response| (response["id"].as_u64().unwrap(), response))
        .collect();
    for (index, arguments) in requests[..requests.len() - 1].iter().enumerate() {
        let response = by_id[&(index as u64 + 1)];
        let result = &response["result"];
        assert_eq!(result["isError"], false, "{response}");
        let metadata = &if arguments["action"] == "read" {
            page_meta(result)
        } else {
            result["structuredContent"].clone()
        };
        assert_eq!(metadata["action"], arguments["action"]);
        check_evidence_output(&catalog, "mcp_structured", metadata);
        if metadata["action"] == "search" {
            check_evidence_search_output(&catalog, "mcp_structured", metadata);
        }
    }
    let result = &by_id[&(requests.len() as u64)]["result"];
    assert_eq!(result["isError"], true, "{result}");
    let error = result["structuredContent"].clone();
    assert!(error["hint"].is_string() && error.get("exit_code").is_none());
    assert_eq!(error["kind"], "not_found");
    check_entry(
        "evidence MCP error",
        &catalog["errors"]["mcp_tool_error"],
        std::slice::from_ref(&error),
        &[extra_field(&error)],
    );
    check_evidence_output(
        &catalog,
        "cli_delete_json",
        &cli(&["delete", "audit", second["snapshot_id"].as_str().unwrap()]),
    );
    check_evidence_output(
        &catalog,
        "cli_delete_json",
        &cli(&["delete", "audit", "--all"]),
    );
}

#[tokio::test]
async fn localhost_evidence_capture_outputs_validate_against_their_schema() {
    use pleb::context::{RuntimeConfig, RuntimeContext};
    use pleb::evidence::{ops::capture_public_snapshot, McpAccess};
    use std::sync::Arc;

    let state = TempStateDir::new();
    let catalog = evidence_schema();
    let origin = super::mcp_and_setup::spawn_mcp_test_origin().await;
    let url = origin.url("/doc");
    let context = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_mcp_batch_for_tests: true,
            cef_renderer_executable: Some(state.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    // Capture uses the CLI's real operation and JSON type with the same local origin as MCP.
    // The production CLI bars localhost capture.
    let captured = capture_public_snapshot(
        &context,
        &"cli".parse().unwrap(),
        &url,
        None,
        None,
        McpAccess::None,
    )
    .await
    .unwrap();
    check_evidence_output(&catalog, "cli_capture_json", &serialized(captured));

    pleb::evidence::ops::init_collection(
        state.path(),
        &"mcp".parse().unwrap(),
        1_000_000,
        4,
        McpAccess::ReadWrite,
    )
    .unwrap();
    let mut mcp = McpTestClient::spawn_io(context);
    mcp.initialize(1, "2025-06-18").await;
    let response = mcp
        .call_tool(
            2,
            "pleb_evidence",
            json!({"action": "capture", "collection": "mcp", "url": url}),
        )
        .await;
    assert_eq!(response["result"]["isError"], false, "{response}");
    check_evidence_output(
        &catalog,
        "mcp_structured",
        &response["result"]["structuredContent"],
    );
    mcp.shutdown().await.unwrap();
}

#[test]
#[ignore = "requires PLEB_TEST_PUBLIC_EVIDENCE_URL for a public origin that permits anonymous capture"]
fn public_evidence_capture_cli_json_matches_its_schema() {
    let state = TempStateDir::new();
    let url = std::env::var("PLEB_TEST_PUBLIC_EVIDENCE_URL").unwrap();
    let output = success(
        pleb(state.path())
            .args(["evidence", "--json", "capture", "audit", &url])
            .output()
            .unwrap(),
    );
    check_evidence_output(&evidence_schema(), "cli_capture_json", &output);
}

#[test]
fn output_schemas_are_additive_open_while_inputs_stay_strict() {
    let catalog = schema_catalog();
    let operations = &catalog["operations"];

    // 1. All 7 MCP inputs remain strictly closed (`additionalProperties: false`).
    for op in OPERATIONS {
        let input = &operations[op]["mcp_input"];
        assert_eq!(
            input["additionalProperties"], false,
            "{op} mcp_input must forbid unknown keys"
        );
        let probe = json!({"unknown_future_flag": true});
        assert!(
            !schema_accepts(input, input, &probe),
            "{op} mcp_input unexpectedly accepted unknown key"
        );
    }

    // 2. Output objects accept additive future 1.x fields under Draft 2020-12
    //    `schema_accepts`, while `schema_accepts_strict` still flags undocumented keys.
    let fetch_schema = &operations["fetch"]["outputs"]["cli_json"];
    let mut fetch_payload = json!({
        "url": URL,
        "final_url": FINAL_URL,
        "status_code": 200,
        "content_type": "text/markdown",
        "title": "Manual",
        "content": "# Manual\n",
        "strategy": "cronet",
        "content_outcome": "complete",
        "acquired_sha256": "0".repeat(64),
        "escalated": false,
        "content_bytes": 9,
        "truncated": false,
        "timing_ms": 1,
        "future_1_x_field": "additive-ok"
    });
    assert!(
        schema_accepts(fetch_schema, fetch_schema, &fetch_payload),
        "FetchOutput must accept additive 1.x fields"
    );
    assert!(
        !schema_accepts_strict(fetch_schema, fetch_schema, &fetch_payload),
        "strict drift check must still catch undocumented FetchOutput keys"
    );

    // 3. FetchMetadataOutput stays additive-open for future fields while explicitly
    //    forbidding `content`.
    let metadata_schema = &operations["fetch"]["outputs"]["cli_metadata_json"];
    assert!(
        !schema_accepts(metadata_schema, metadata_schema, &fetch_payload),
        "FetchMetadataOutput must reject payloads carrying `content`"
    );
    fetch_payload.as_object_mut().unwrap().remove("content");
    assert!(
        schema_accepts(metadata_schema, metadata_schema, &fetch_payload),
        "FetchMetadataOutput must accept additive 1.x metadata fields"
    );

    // 4. ErrorEnvelope accepts additive 1.x fields under `schema_accepts`.
    let error_schema = &catalog["errors"]["cli_error_envelope"];
    let error_payload = json!({
        "error": "usage error",
        "kind": "invalid_input",
        "exit_code": 6,
        "future_detail": "ok"
    });
    assert!(schema_accepts(error_schema, error_schema, &error_payload));
    assert!(!schema_accepts_strict(
        error_schema,
        error_schema,
        &error_payload
    ));
}

#[test]
fn help_names_environment_variables_without_echoing_local_settings() {
    let state = TempStateDir::new();
    let output = pleb(state.path())
        .args(["mcp", "--help"])
        .env("PLEB_PROXY", "http://127.0.0.1:39872")
        .env("PLEB_CDP_URL", "ws://127.0.0.1:39873")
        .env("PLEB_MCP_PROFILE", "core")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for name in [
        "PLEB_HOME",
        "PLEB_PROXY",
        "PLEB_CDP_URL",
        "PLEB_MCP_PROFILE",
    ] {
        assert!(help.contains(&format!("[env: {name}]")), "{name}");
    }
    assert!(!help.contains(state.path().to_str().unwrap()));
    assert!(!help.contains("127.0.0.1:3987"));
}

#[test]
fn contract_golden_snapshots_are_current() {
    use clap::CommandFactory;

    let update = std::env::var_os("PLEB_UPDATE_GOLDENS").is_some_and(|v| v == "1");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let golden_dir = root.join("tests/golden");

    // 1. Canonical `pleb schema all` contract snapshot (version normalized).
    let mut catalog = schema_catalog();
    catalog["pleb_version"] = json!("<PLEB_VERSION>");
    let schema_golden = format!("{}\n", serde_json::to_string_pretty(&catalog).unwrap());

    // 2. Canonical MCP `tools/list` wire definition snapshot.
    let state = TempStateDir::new();
    let mcp_responses = mcp_exchange(
        state.path(),
        [
            (1, "initialize", initialize_params("2025-11-25")),
            (2, "tools/list", json!({})),
        ],
    );
    let tools_golden = format!(
        "{}\n",
        serde_json::to_string_pretty(&mcp_responses[1]["result"]["tools"]).unwrap()
    );

    // 3. Deterministic CLI `--help` snapshot for root and every top-level subcommand.
    let mut cmd = pleb::cli::Cli::command()
        .term_width(100)
        .max_term_width(100);
    cmd.build();
    let version = env!("CARGO_PKG_VERSION");
    let normalize = |raw: String| raw.replace(version, "<PLEB_VERSION>");
    let mut help_sections = vec![format!(
        "=== pleb --help ===\n{}",
        normalize(cmd.render_long_help().to_string())
    )];
    let sub_names: Vec<String> = cmd
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .map(|sub| sub.get_name().to_string())
        .collect();
    for name in sub_names {
        let mut sub = cmd
            .find_subcommand_mut(&name)
            .expect("subcommand exists")
            .clone()
            .term_width(100)
            .max_term_width(100);
        help_sections.push(format!(
            "=== pleb {name} --help ===\n{}",
            normalize(sub.render_long_help().to_string())
        ));
    }
    let help_golden = format!("{}\n", help_sections.join("\n"));

    let mut stale = Vec::new();
    for (filename, expected) in [
        ("schema_all.json", schema_golden),
        ("mcp_tools_list.json", tools_golden),
        ("cli_help.txt", help_golden),
    ] {
        let path = golden_dir.join(filename);
        let committed = std::fs::read_to_string(&path).ok();
        if committed.as_deref() != Some(expected.as_str()) {
            if update {
                std::fs::create_dir_all(&golden_dir).unwrap();
                std::fs::write(&path, expected).unwrap();
            } else {
                stale.push(filename);
            }
        }
    }
    assert!(
        stale.is_empty(),
        "stale contract golden snapshots: {stale:?}; run PLEB_UPDATE_GOLDENS=1 cargo test --features cronet --test cli_tests contract_golden_snapshots_are_current"
    );
}
