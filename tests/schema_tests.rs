use pleb::crawl::{
    CrawlFailure, CrawlPage, CrawlResult, DiscoveredDocumentLeaf, DocumentLeafKind, MapResult,
    TraversalStopReason,
};
use pleb::extract::ExtractMode;
use pleb::fetch::{
    BatchItemResult, ContentOutcome, FetchError, FetchMetadataOutput, FetchOutput,
    StagedAssetOutput,
};
use pleb::policy::BlockReason;
use pleb::search::{SearchResponse, SearchResult};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const OPERATIONS: [&str; 6] = ["fetch", "extract", "search", "crawl", "map", "status"];
const UNWRITABLE: &str = "/dev/null/unwritable";
const URL: &str = "https://example.com/manual";
const FINAL_URL: &str = "https://example.com/manual/";
const DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";

struct StateDirectory(PathBuf);

impl StateDirectory {
    fn new() -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/pleb-t-{}-{sequence}", std::process::id()));
        let mut directory = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.create(&path).unwrap();
        Self(path)
    }
}

impl Drop for StateDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pleb(home: impl AsRef<Path>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
    command
        .env("PLEB_HOME", home.as_ref())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_CDP_URL")
        .env_remove("PLEB_PROXY");
    command
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn schema_catalog() -> Value {
    success(pleb(UNWRITABLE).arg("schema").output().unwrap())
}

#[test]
fn schema_cli_is_offline_and_deterministic() {
    let catalog = schema_catalog();
    assert_eq!(catalog["contract_version"], 1);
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
    let state = StateDirectory::new();
    let unused_home = state.0.join("unused");
    success(
        pleb(&unused_home)
            .args(["schema", "status"])
            .output()
            .unwrap(),
    );
    assert!(!unused_home.exists());
}

fn invalid_operation() -> Value {
    let output = pleb(UNWRITABLE)
        .args(["schema", "invalid_op", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["kind"], "invalid_input");
    assert_eq!(error["exit_code"], 1);
    error
}

#[cfg(unix)]
#[test]
fn schema_stdout_failure_emits_json_error() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = pleb(UNWRITABLE)
        .args(["schema", "--json"])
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
            accepts(schema, schema, instance),
            "{label} rejected {instance}"
        );
    }
    for instance in invalid {
        assert!(
            !accepts(schema, schema, instance),
            "{label} accepted {instance}"
        );
    }
}

// Evaluates the Draft 2020-12 keywords used by the catalog. Object expectations
// are ignored for non-objects unless a type assertion also applies.
fn accepts(root: &Value, schema: &Value, value: &Value) -> bool {
    if let Some(result) = schema.as_bool() {
        return result;
    }
    let check = |subschema: &Value| accepts(root, subschema, value);
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference.strip_prefix("#/$defs/").unwrap();
        if !check(root["$defs"].get(name).expect("reference must resolve")) {
            return false;
        }
    }
    if let Some(kind) = schema["type"].as_str() {
        let matches = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
            "null" => value.is_null(),
            other => panic!("unimplemented type {other}"),
        };
        if !matches {
            return false;
        }
    }
    if schema
        .get("const")
        .is_some_and(|expected| expected != value)
        || schema["enum"]
            .as_array()
            .is_some_and(|items| !items.contains(value))
        || schema["oneOf"]
            .as_array()
            .is_some_and(|cases| cases.iter().filter(|case| check(case)).count() != 1)
        || schema["anyOf"]
            .as_array()
            .is_some_and(|cases| !cases.iter().any(check))
        || schema["allOf"]
            .as_array()
            .is_some_and(|cases| !cases.iter().all(check))
        || schema.get("not").is_some_and(check)
        || (schema.get("if").is_some_and(check)
            && schema.get("then").is_some_and(|then| !check(then)))
    {
        return false;
    }
    if let Some(map) = value.as_object() {
        if schema["required"].as_array().is_some_and(|names| {
            names
                .iter()
                .any(|name| !map.contains_key(name.as_str().unwrap()))
        }) {
            return false;
        }
        for (key, field) in map {
            if let Some(property) = schema["properties"]
                .get(key)
                .or_else(|| schema.get("additionalProperties"))
            {
                if !accepts(root, property, field) {
                    return false;
                }
            }
        }
    }
    let within = |number, min: &str, max: &str| {
        schema[min].as_f64().is_none_or(|bound| number >= bound)
            && schema[max].as_f64().is_none_or(|bound| number <= bound)
    };
    if let Some(items) = value.as_array() {
        if !within(items.len() as f64, "minItems", "maxItems")
            || schema
                .get("items")
                .is_some_and(|item| !items.iter().all(|value| accepts(root, item, value)))
        {
            return false;
        }
    }
    if let Some(string) = value.as_str() {
        if !within(string.chars().count() as f64, "minLength", "maxLength") {
            return false;
        }
        if let Some(pattern) = schema["pattern"].as_str() {
            let matches = match pattern {
                r"\S" => string.chars().any(|c| !c.is_whitespace()),
                r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S" => string
                    .trim_start()
                    .split_once(':')
                    .is_some_and(|(scheme, target)| {
                        (scheme.eq_ignore_ascii_case("http")
                            || scheme.eq_ignore_ascii_case("https"))
                            && !target.trim_start().is_empty()
                    }),
                "^[0-9a-fA-F]{64}$" => {
                    string.len() == 64 && string.bytes().all(|b| b.is_ascii_hexdigit())
                }
                "^[0-9a-f]{64}$" => {
                    string.len() == 64
                        && string
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                }
                other => panic!("unimplemented pattern {other}"),
            };
            if !matches {
                return false;
            }
        }
    }
    value
        .as_f64()
        .is_none_or(|n| within(n, "minimum", "maximum"))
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
            json!({"url": "http://localhost/", "section": "Install", "offset": 10}),
            json!({"render": "cdp", "no_navigate": true}),
            json!({"render": "cdp", "no_navigate": true, "url": URL}),
            json!({"url": URL, "format": "axtree", "render": "cdp"}),
            json!({"urls": [URL, FINAL_URL], "resources": "manifest", "max_chars_per_url": 12000}),
            json!({"url": URL, "max_bytes": 500_000, "outline": false, "focus": "query", "offset": 0}),
            json!({"url": URL, "sections": ["Intro", "Install"], "resource_kinds": ["image"], "expected_sha256": "A".repeat(64)}),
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
            json!({"requests": [{"section": "Intro"}]}),
            json!({"requests": [{"url": URL, "focus": "query"}], "format": "html"}),
            json!({"requests": [{"url": URL, "outline": true}], "format": "text"}),
            json!({"requests": [{"url": URL}], "offset": 0}),
            json!({"requests": [{"url": URL}], "no_navigate": false}),
            json!({"requests": [{"url": URL}], "sections": ["Intro"]}),
            json!({"requests": [{"url": URL}], "render": "cef"}),
            json!({"requests": [{"url": URL}], "render": "cdp"}),
            json!({"requests": [{"url": URL}], "wait_for_selector": "main"}),
            json!({"requests": [{"url": URL, "expected_sha256": "g".repeat(64)}]}),
            json!({"requests": [{"url": URL, "resource_kinds": ["video"]}]}),
            json!({"url": URL, "format": "html", "section": " "}),
            json!({"url": URL, "sections": "Intro"}),
            json!({"url": URL, "sections": []}),
            json!({"url": URL, "sections": vec!["Intro"; 17]}),
            json!({"url": URL, "sections": ["Intro"], "section": "Install"}),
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
            json!({"url": URL, "format": "text", "section": "Install"}),
            json!({"url": URL, "focus": "query", "offset": 1}),
            json!({"url": URL, "outline": true, "section": "Install"}),
            json!({"url": URL, "outline": true, "focus": "query"}),
        ],
    );
    check_entry(
        "extract input",
        &operations["extract"]["mcp_input"],
        &[
            json!({"content": "<p>Text</p>", "outline": true}),
            json!({"content": "Text", "sections": ["A", "B"], "resource_kinds": ["diagram"]}),
            json!({"artifact_path": "manual.pdf", "url": URL, "offset": 10, "section": "Intro"}),
        ],
        &[
            json!({}),
            json!({"content": "", "artifact_path": "manual.pdf"}),
            json!({"artifact_path": " "}),
            json!({"content": "Text", "format": "axtree"}),
            json!({"content": "Text", "resources": "diagrams"}),
            json!({"content": "Text", "section": "Intro", "focus": "query"}),
            json!({"content": "Text", "outline": true, "offset": 1}),
            json!({"content": "Text", "sections": ["A", " "]}),
            json!({"content": "Text", "resource_kinds": [null]}),
            json!({"content": "Text", "expected_sha256": "a".repeat(64)}),
        ],
    );
    check_entry(
        "search input",
        &operations["search"]["mcp_input"],
        &[json!({"query": "manual", "provider": "federated", "limit": 8})],
        &[
            json!({"query": " "}),
            json!({"query": "manual", "limit": 21}),
        ],
    );
    check_entry(
        "crawl input",
        &operations["crawl"]["mcp_input"],
        &[json!({"url": URL, "depth": 0, "include_leaves": true})],
        &[
            json!({"url": URL, "depth": 6}),
            json!({"url": URL, "max_attempts": 0}),
        ],
    );
    check_entry(
        "map input",
        &operations["map"]["mcp_input"],
        &[json!({"url": URL, "limit": 5000, "use_sitemap": false})],
        &[
            json!({"url": URL, "limit": 5001}),
            json!({"url": URL, "max_attempts": 201}),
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
        pre_slice_sections: None,
        timing_ms: 1,
        warning: None,
        resources: vec![],
        sections: vec![
            pleb::extract::SectionMatch {
                selector: "Manual".into(),
                matched: true,
                content_bytes: 9,
                truncated: true,
                warning: None,
            },
            pleb::extract::SectionMatch {
                selector: "Missing".into(),
                matched: false,
                content_bytes: 0,
                truncated: false,
                warning: Some("heading is absent".into()),
            },
        ],
        tools: vec![],
        ui_gates: vec![],
    }
}

fn mcp_responses(state: &Path) -> Vec<Value> {
    let mut child = pleb(state)
        .args(["--no-daemon", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for (id, method, params) in [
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
        ] {
            writeln!(
                stdin,
                "{}",
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
            )
            .unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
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
        ],
        &[without(&success, "ok"), invalid_batch_match],
    );
    check_entry(
        "stage",
        &fetch["cli_stage_json"],
        std::slice::from_ref(&stage),
        &[without(&stage, "staged_path")],
    );

    let state = StateDirectory::new();
    let input = state.0.join("manual.html");
    std::fs::write(&input, "<html><head><title>Manual</title></head><body><main><p>Manual content.</p></main></body></html>").unwrap();
    let extract = |args: &[&str]| {
        let result = pleb(&state.0)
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
    check_entry(
        "extract",
        &operations["extract"]["outputs"]["cli_json"],
        &[offline, offline_metadata],
        &[invalid_extract],
    );

    let search = serialized(SearchResponse {
        provider: "federated",
        providers_used: vec!["brave", "exa"],
        results: vec![SearchResult {
            title: "Manual".into(),
            url: URL.into(),
            snippet: "Manual".into(),
            extra_snippets: vec!["Reference".into()],
            alternate_urls: vec![FINAL_URL.into()],
        }],
        timing_ms: 3,
        paced_ms: 2,
        collapsed_duplicates: 1,
        fallback_from: vec!["tavily"],
    });
    let mut invalid_search = search.clone();
    invalid_search["results"][0]["snippet"] = json!(false);
    check_entry(
        "search",
        &operations["search"]["outputs"]["cli_json"],
        &[search],
        &[invalid_search],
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
    };
    let crawl = serialized(CrawlResult {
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
            slice_origin: Default::default(),
            acquired_sha256: output.acquired_sha256,
            warning: None,
        }],
        extract_mode: ExtractMode::Clean,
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
    let mut invalid_crawl = crawl.clone();
    invalid_crawl["pages"][0]["url"] = json!(123);
    check_entry(
        "crawl",
        &operations["crawl"]["outputs"]["cli_json"],
        &[crawl],
        &[invalid_crawl],
    );

    let map = serialized(MapResult {
        urls: vec![FINAL_URL.into()],
        timing_ms: 3,
        from_sitemap: 1,
        pages_attempted: 2,
        sitemaps_fetched: 1,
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

    let status = self::success(pleb(&state.0).args(["status", "--json"]).output().unwrap());
    let responses = mcp_responses(&state.0);
    let status_result = &responses[1]["result"];
    let error_result = &responses[2]["result"];
    assert_eq!(status_result["isError"], false);
    assert_eq!(error_result["isError"], true, "{error_result}");
    assert_eq!(responses[3]["result"]["isError"], false);
    let decode = |result: &Value| {
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let mcp_status = decode(status_result);
    let mcp_error = decode(error_result);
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
        &[without(&mcp_error, "exit_code")],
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
        ("fetch", 5),
        ("extract", 1),
        ("search", 1),
        ("crawl", 1),
        ("map", 1),
        ("status", 2),
    ] {
        assert_eq!(
            operations[operation]["outputs"].as_object().unwrap().len(),
            count
        );
    }
}

#[test]
fn tools_list_matches_catalog_properties_without_privileged_or_future_inputs() {
    let catalog = schema_catalog();
    let state = StateDirectory::new();
    let responses = mcp_responses(&state.0);
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), OPERATIONS.len());
    for name in OPERATIONS {
        let operation = &catalog["operations"][name];
        let input = &operation["mcp_input"];
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == operation["tool"])
            .unwrap();
        assert_eq!(
            tool["inputSchema"]["properties"], input["properties"],
            "{name}"
        );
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
        for field in ["expected_sha256", "requests"] {
            assert_eq!(
                input["properties"].get(field).is_some(),
                name == "fetch",
                "{name}: {field}"
            );
        }
        if let Some(formats) = input["properties"]["format"]["enum"].as_array() {
            assert!(!formats.contains(&json!("raw")), "{name}");
        }
        assert!(
            operation["outputs"].get("mcp_structured").is_none(),
            "{name}"
        );
    }
}
