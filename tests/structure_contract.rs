//! Public structure reads are checked against authored row facts and original
//! projection bytes, independently of the HTML and PDF extraction APIs.
mod common;

use common::{
    mcp_fixture_call, mcp_tool_call, page_meta, schema_accepts_strict, McpTestClient,
    MockHttpResponse, MockHttpServer, PlebCmd, TempStateDir,
};
use pleb::schema::{contract_catalog, SchemaOperation};
use pleb::sha256_hex;
use serde_json::{json, Value};
use std::process::Output;

const PLAN: &str = concat!(
    "<main><h1>料金と利用</h1><table><thead><tr>",
    r#"<th id="plan" scope="col">Plan</th><th id="rate" scope="col">Rate</th>"#,
    r#"<th id="peak" scope="col">Burst</th></tr></thead><tbody>"#,
    r#"<tr><th id="pro" scope="row" rowspan="2">βéta 🚲</th>"#,
    r#"<td headers="pro rate">17</td><td headers="pro peak">81</td></tr>"#,
    r#"<tr><td headers="pro rate">19</td><td headers="pro peak">83</td></tr>"#,
    "</tbody></table></main>"
);

fn blank() -> String {
    PLAN.replace(r#" rowspan="2""#, "")
        .replace(
            r#"<tr><td headers="pro rate">19"#,
            r#"<tr><td></td><td headers="rate">19"#,
        )
        .replace(r#"<td headers="pro peak">83"#, r#"<td headers="peak">83"#)
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn extract(state: &TempStateDir, bytes: &[u8], mime: &str, extra: &[&str]) -> Output {
    PlebCmd::new(state.path())
        .args(["--json", "extract", "-", "--content-type", mime])
        .args(extra)
        .stdin(bytes)
        .output()
}

fn html(state: &TempStateDir, source: &str, selector: &str) -> Value {
    success(extract(
        state,
        source.as_bytes(),
        "text/html",
        &["--structure", selector],
    ))
}

fn default_projection(state: &TempStateDir, source: &[u8], mime: &str) -> String {
    let normal = success(extract(state, source, mime, &[]));
    assert!(normal.get("structure").is_none());
    normal["content"].as_str().unwrap().to_owned()
}

fn check_schema(op: SchemaOperation, variant: &str, value: &Value) {
    let schema = &contract_catalog(op)["outputs"][variant];
    assert!(
        schema_accepts_strict(schema, schema, value),
        "{op:?} {variant} {value}"
    );
}

fn range(value: &Value) -> std::ops::Range<usize> {
    value["byte_start"].as_u64().unwrap() as usize..value["byte_end"].as_u64().unwrap() as usize
}

fn check_source(view: &Value, bytes: &[u8], projection: &str) {
    assert_eq!(view["acquired_sha256"], sha256_hex(bytes), "{view}");
    assert_eq!(view["projected_sha256"], sha256_hex(projection.as_bytes()));
    assert_eq!(view["scope"], "clean");
    assert!(!view["extractor_version"].as_str().unwrap().is_empty());
    let digest = view["structure_sha256"].as_str().unwrap();
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
}

fn check_cells<'a>(view: &'a Value, projection: &str, row: u64, expected: &[&str]) -> &'a [Value] {
    assert_eq!(view["status"], "available", "{view}");
    assert_eq!(view["row"]["table"], 1);
    assert_eq!(view["row"]["row"], row);
    let cells = view["row"]["cells"].as_array().unwrap();
    assert_eq!(cells.len(), expected.len(), "{view}");
    let context = view["row"]["context"].as_array().unwrap();
    let mut origins = std::collections::BTreeMap::new();
    for cell in cells.iter().chain(context) {
        let index = cell["index"].as_u64().unwrap();
        assert!(index > 0 && origins.insert(index, cell).is_none());
        assert_eq!(cell["text"], &projection[range(cell)], "{cell}");
    }
    let mut column = 1;
    for (cell, text) in cells.iter().zip(expected) {
        assert_eq!(cell["column"], column);
        let width = cell["column_span"].as_u64().unwrap();
        assert!(width > 0);
        column += width;
        let start = cell["row"].as_u64().unwrap();
        assert!(start > 0 && start <= row && row < start + cell["row_span"].as_u64().unwrap());
        assert_eq!(cell["inherited"], start < row);
        for header in cell["headers"].as_array().unwrap() {
            let reference = origins[&header.as_u64().unwrap()];
            assert_ne!(reference["role"], "data");
        }
        let quote = &projection[range(cell)];
        assert!(
            quote == *text || (!text.is_empty() && quote == format!("**{text}**")),
            "{quote:?} != {text:?}"
        );
    }
    cells
}

#[test]
fn default_advice_tracks_relationships_without_changing_quotes_or_pins() {
    let state = TempStateDir::new();
    let source = include_str!("corpus/frontier_table_relationship_advisory.html");
    let aligned = source.replace(
        r#"headers="b">17</td><td headers="q">83"#,
        r#"headers="q">17</td><td headers="b">83"#,
    );
    let suppressed = aligned.replace(r#"headers="q">17"#, r#"headers="">17"#);
    let plain =
        |src: &str, flags: &[&str]| success(extract(&state, src.as_bytes(), "text/html", flags));
    let original = plain(source, &[]);
    let control = plain(&aligned, &[]);
    assert_eq!(original["content"], control["content"]);
    assert!(control["warning"].is_null());
    assert_ne!(original["acquired_sha256"], control["acquired_sha256"]);
    for read in [
        original.clone(),
        plain(&suppressed, &[]),
        plain(PLAN, &[]),
        plain(source, &["--find", "17"]),
        plain(source, &["--section", "#1"]),
    ] {
        assert!(read["warning"]
            .as_str()
            .unwrap()
            .contains("--structure tables"));
        assert_eq!(read["content_outcome"], "complete");
    }
    for read in [
        plain(&blank(), &[]),
        plain(source, &["--outline"]),
        plain(source, &["--find", "missing"]),
        plain(source, &["--focus", "EU 17"]),
        html(&state, source, "1:3"),
    ] {
        assert!(read["warning"].is_null(), "{read}");
    }
    let mixed = format!(
        "<main><h1>Ordinary</h1><table><tr><th>City</th><th>Days</th></tr>\
         <tr><td>Tokyo</td><td>5</td></tr></table>{}</main>",
        source
            .split_once("<main>")
            .unwrap()
            .1
            .trim_end()
            .trim_end_matches("</main>")
    );
    for flags in [
        &["--section", "#1"],
        &["--find", "Tokyo"],
        &["--focus", "Tokyo"],
    ] {
        let first = plain(&mixed, flags);
        assert!(first["content"].as_str().unwrap().contains("Tokyo"));
        assert!(first["warning"].is_null(), "{first}");
    }
    let second = plain(&mixed, &["--section", "#2"]);
    assert!(second["warning"]
        .as_str()
        .unwrap()
        .contains("--structure tables"));
    let clipped = plain(
        &format!(
            "<h1>Intro</h1><p>{}</p>{source}",
            "About the service. ".repeat(40)
        ),
        &["--max-bytes", "150"],
    );
    assert_eq!(clipped["truncated"], true);
    assert!(clipped["warning"].is_null());
    let bad = extract(
        &state,
        aligned.as_bytes(),
        "text/html",
        &[
            "--structure",
            "1:3",
            "--expect-sha256",
            original["acquired_sha256"].as_str().unwrap(),
        ],
    );
    assert_eq!(bad.status.code(), Some(8));
    assert!(bad.stdout.is_empty());
}

#[test]
fn identical_markdown_resolves_to_inherited_or_explicit_blank() {
    let state = TempStateDir::new();
    let projection = default_projection(&state, PLAN.as_bytes(), "text/html");
    assert_eq!(
        default_projection(&state, blank().as_bytes(), "text/html"),
        projection
    );
    let inventory = html(&state, PLAN, "tables");
    check_schema(SchemaOperation::Extract, "cli_json", &inventory);
    let summary = &inventory["structure"];
    check_source(summary, PLAN.as_bytes(), &projection);
    assert_eq!(summary["status"], "available");
    assert!(summary["row"].is_null());
    assert_eq!(summary["tables"].as_array().unwrap().len(), 1);
    let table = &summary["tables"][0];
    assert_eq!(table["table"], 1);
    assert_eq!(table["rows"], 3);
    assert_eq!(table["columns"], 3);
    assert_eq!(table["partial"], false);
    assert_eq!(table["origin"], "html_table");
    let excerpt = &projection[range(table)];
    assert!(excerpt.contains("Plan") && excerpt.contains("83") && !excerpt.contains("料金"));

    let inherited = &html(&state, PLAN, "1:3")["structure"];
    let explicit = &html(&state, &blank(), "1:3")["structure"];
    check_source(inherited, PLAN.as_bytes(), &projection);
    check_source(explicit, blank().as_bytes(), &projection);
    assert_eq!(inherited["structure_sha256"], summary["structure_sha256"]);
    assert_ne!(explicit["structure_sha256"], inherited["structure_sha256"]);
    let cells = check_cells(inherited, &projection, 3, &["βéta 🚲", "19", "83"]);
    assert_eq!(cells[0]["role"], "row_header");
    assert_eq!(cells[0]["index"], 4);
    assert_eq!(cells[0]["row"], 2);
    assert_eq!(cells[0]["row_span"], 2);
    for (index, header) in [(1, 2), (2, 3)] {
        let mut refs: Vec<usize> = serde_json::from_value(cells[index]["headers"].clone()).unwrap();
        refs.sort_unstable();
        assert_eq!(refs, [header, 4]);
        assert_eq!(cells[index]["declared_headers"], true);
        assert_eq!(cells[index]["role"], "data");
    }
    let cells = check_cells(explicit, &projection, 3, &["", "19", "83"]);
    assert_eq!(cells[0]["row"], 3);
    assert!(range(&cells[0]).is_empty());
    assert_eq!(cells[1]["headers"], json!([2]));
    assert_eq!(cells[2]["headers"], json!([3]));
}

#[test]
fn column_span_is_one_source_and_missing_coordinates_remain_unknown() {
    let state = TempStateDir::new();
    let source = concat!(
        "<table><tr><th>Plan</th><th>Rate</th><th>Burst</th></tr>",
        "<tr><td colspan='2'>Shared</td><td>71</td></tr></table>"
    );
    let projection = default_projection(&state, source.as_bytes(), "text/html");
    let view = &html(&state, source, "1:2")["structure"];
    let cells = check_cells(view, &projection, 2, &["Shared", "71"]);
    assert_eq!(cells[0]["column_span"], 2);
    assert_eq!(cells[1]["column"], 3);
    let sparse = source.replace(" colspan='2'", "");
    let view = &html(&state, &sparse, "1:2")["structure"];
    assert_eq!(view["status"], "partial", "{view}");
    if let Some(cells) = view["row"]["cells"].as_array() {
        assert!(cells.iter().all(|c| c["column"] != 3), "{view}");
    }
    assert_ne!(view["certified_absent"], true);
}

#[test]
fn unknown_rows_and_small_budgets_never_certify_absence_or_return_half_a_row() {
    let state = TempStateDir::new();
    for (source, selector, status) in [
        ("<p>No grid here</p>", "tables", "none"),
        (PLAN, "1:4", "out_of_range"),
        (PLAN, "2:1", "out_of_range"),
    ] {
        let view = &html(&state, source, selector)["structure"];
        assert_eq!(view["status"], status, "{view}");
        assert!(view["row"].is_null());
        assert_ne!(view["certified_absent"], true);
    }
    let output = success(extract(
        &state,
        PLAN.as_bytes(),
        "text/html",
        &["--structure", "1:3", "--max-bytes", "8"],
    ));
    let view = &output["structure"];
    assert_eq!(view["status"], "limited", "{output}");
    assert!(view["row"].is_null());
    assert_eq!(view["acquired_sha256"], sha256_hex(PLAN.as_bytes()));
    let missing = success(extract(
        &state,
        PLAN.as_bytes(),
        "text/html",
        &["--structure", "1:99", "--max-bytes", "8"],
    ));
    assert_eq!(missing["truncated"], true);
    assert!(missing["content"].as_str().unwrap().len() <= 8);
    assert_eq!(missing["structure"]["status"], "out_of_range");
    assert_eq!(missing["structure"]["reason"], "unknown_row");
    assert!(missing["structure"]["row"].is_null());
    for selector in ["0:1", "1:0", "1", "1:2:3", "18446744073709551616:2"] {
        let bad = extract(
            &state,
            PLAN.as_bytes(),
            "text/html",
            &["--structure", selector],
        );
        assert_eq!(bad.status.code(), Some(6), "{selector}");
        assert!(bad.stdout.is_empty());
    }
    let stale = extract(
        &state,
        blank().as_bytes(),
        "text/html",
        &[
            "--structure",
            "1:3",
            "--expect-sha256",
            &sha256_hex(PLAN.as_bytes()),
        ],
    );
    assert!(!stale.status.success() && stale.stdout.is_empty());
}

#[tokio::test]
async fn loopback_fetch_matches_offline_cli_and_negotiated_mcp_metadata() {
    let state = TempStateDir::new();
    let projection = default_projection(&state, PLAN.as_bytes(), "text/html");
    let server = MockHttpServer::spawn(|_| MockHttpResponse::html(PLAN)).await;
    let url = server.url("/tiers");
    let fetched = success(
        PlebCmd::new(state.path())
            .args([
                "--json",
                "fetch",
                "--no-daemon",
                "--render",
                "cronet",
                &url,
                "--structure",
                "1:3",
            ])
            .output_async()
            .await,
    );
    check_schema(SchemaOperation::Fetch, "cli_json", &fetched);
    check_source(&fetched["structure"], PLAN.as_bytes(), &projection);
    check_cells(
        &fetched["structure"],
        &projection,
        3,
        &["βéta 🚲", "19", "83"],
    );
    for (op, name, args) in [
        (
            SchemaOperation::Extract,
            "pleb_extract",
            json!({"content": PLAN, "content_type":"text/html", "structure":"1:3"}),
        ),
        (
            SchemaOperation::Fetch,
            "pleb_fetch",
            json!({"url":url, "render":"cronet", "structure":"1:3"}),
        ),
    ] {
        let reply = mcp_fixture_call(mcp_tool_call("é-🚲", name, args), true).await;
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let meta = page_meta(&reply["result"]);
        check_schema(op, "mcp_structured", &meta);
        check_source(&meta["structure"], PLAN.as_bytes(), &projection);
        assert_eq!(meta["structure"]["row"], fetched["structure"]["row"]);
        assert_eq!(
            meta["structure"]["structure_sha256"],
            fetched["structure"]["structure_sha256"]
        );
    }
}

#[tokio::test]
async fn mcp_wire_budget_keeps_row_atomic_under_json_escaping() {
    let state = TempStateDir::new();
    let mut client = McpTestClient::spawn_cmd(PlebCmd::new(state.path()).arg("mcp"));
    client.initialize(1, "2025-06-18").await;
    let source = PLAN.replace(">83<", &format!(">{}<", r#""\"#.repeat(48_000)));
    let call = mcp_tool_call(
        "🚲-\"-\\",
        "pleb_extract",
        json!({
            "content": source, "content_type":"text/html", "max_bytes":262144, "structure":"1:3"
        }),
    );
    let (wire, reply) = client.send_with_wire_size(&call).await;
    client.shutdown().await.unwrap();
    assert!(wire <= pleb::mcp::MAX_MCP_BATCH_RESPONSE_BYTES, "{wire}");
    assert_eq!(reply["result"]["isError"], false);
    let meta = page_meta(&reply["result"]);
    assert_eq!(meta["structure"]["status"], "limited");
    assert!(meta["structure"]["row"].is_null());
    assert_eq!(
        meta["structure"]["acquired_sha256"],
        sha256_hex(source.as_bytes())
    );
}

fn evidence(state: &TempStateDir, args: &[&str]) -> Output {
    PlebCmd::new(state.path())
        .args(["--json", "evidence"])
        .args(args)
        .output()
}

fn capture(state: &TempStateDir, source: &str) -> Value {
    success(
        PlebCmd::new(state.path())
            .args([
                "--json",
                "evidence",
                "import",
                "rates",
                "-",
                "--url",
                "https://docs.example/rates",
                "--content-type",
                "text/html",
                "--allow-mcp-exposure",
            ])
            .stdin(source.as_bytes())
            .output(),
    )
}

fn paired_captures(state: &TempStateDir) -> [Value; 2] {
    success(evidence(
        state,
        &["init", "rates", "--mcp-access", "read-only"],
    ));
    let pair = [capture(state, PLAN), capture(state, &blank())];
    assert_eq!(pair[0]["projected_sha256"], pair[1]["projected_sha256"]);
    assert_ne!(pair[0]["acquired_sha256"], pair[1]["acquired_sha256"]);
    assert_ne!(pair[0]["snapshot_id"], pair[1]["snapshot_id"]);
    pair
}

#[tokio::test]
async fn mcp_row_retries_require_the_exact_utf8_budget_on_live_and_archive_reads() {
    let state = TempStateDir::new();
    let capture = paired_captures(&state);
    let citation = capture[0]["citation"].as_str().unwrap();
    let digest = sha256_hex(PLAN.as_bytes());
    let full = html(&state, PLAN, "1:3");
    let expected = full["content"].as_str().unwrap();
    let bytes = expected.len();
    assert!(bytes > expected.chars().count());
    let mut client = McpTestClient::spawn_cmd(PlebCmd::new(state.path()).arg("mcp"));
    client.initialize(1, "2025-06-18").await;
    for (name, mut args) in [
        (
            "pleb_extract",
            json!({"content": PLAN, "content_type":"text/html"}),
        ),
        (
            "pleb_evidence",
            json!({"action":"read", "citation":citation}),
        ),
    ] {
        for (selector, limit) in [("1:99", 8), ("1:3", bytes - 1), ("1:3", bytes)] {
            args["structure"] = json!(selector);
            args["max_bytes"] = json!(limit);
            let request = mcp_tool_call(format!("{name}-{limit}"), name, args.clone());
            let (size, reply) = client.send_with_wire_size(&request).await;
            assert!(size <= pleb::mcp::MAX_MCP_BATCH_RESPONSE_BYTES);
            let result = &reply["result"];
            assert_eq!(result["isError"], false, "{reply}");
            let meta = page_meta(result);
            let body = common::page_text(result);
            assert!(body.len() <= limit);
            assert!(meta["next_offset"].is_null());
            let view = &meta["structure"];
            assert_eq!(view["acquired_sha256"], digest);
            assert_eq!(
                view["structure_sha256"],
                full["structure"]["structure_sha256"]
            );
            if name == "pleb_extract" {
                args["expected_sha256"] = view["acquired_sha256"].clone();
            } else {
                assert_eq!(view["citation"], citation);
                args["citation"] = view["citation"].clone();
            }
            if limit == bytes {
                assert_eq!(view["status"], "available");
                assert_eq!(meta["truncated"], false);
                assert_eq!(body, expected);
                assert_eq!(view["row"]["cells"][0]["text"], "βéta 🚲");
            } else {
                assert_eq!(meta["truncated"], true);
                assert!(view["row"].is_null());
                assert!(!body.contains("βéta") && !body.contains(" = "), "{body}");
                if selector == "1:99" {
                    assert_eq!(view["status"], "out_of_range");
                    assert_eq!(view["reason"], "unknown_row");
                } else {
                    assert_eq!(view["status"], "limited");
                    assert_eq!(view["reason"], "max_bytes");
                    assert_eq!(view["required_bytes"], bytes);
                }
            }
        }
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn capture_replays_both_editions_offline_through_cli_and_mcp() {
    let state = TempStateDir::new();
    let captures = paired_captures(&state);
    let mut client = McpTestClient::spawn_cmd(PlebCmd::new(state.path()).arg("mcp"));
    client.initialize(1, "2025-06-18").await;
    let mut hashes = vec![];
    for (i, (source, expected)) in [(PLAN.to_owned(), "βéta 🚲"), (blank(), "")]
        .into_iter()
        .enumerate()
    {
        let citation = captures[i]["citation"].as_str().unwrap();
        let regular = success(evidence(&state, &["read", citation, "--verify-blob"]));
        assert!(captures[i]["warning"].is_null());
        assert_eq!(
            regular["provenance"]["warning"]
                .as_str()
                .is_some_and(|msg| msg.contains("--structure tables")),
            i == 0
        );
        let compact = client
            .call_tool(
                i + 20,
                "pleb_evidence",
                json!({"action":"read", "citation":citation}),
            )
            .await;
        assert_eq!(
            page_meta(&compact["result"])["provenance"]["warning"],
            regular["provenance"]["warning"]
        );
        let projection = regular["content"].as_str().unwrap();
        let cli = success(evidence(
            &state,
            &["read", citation, "--structure", "1:3", "--verify-blob"],
        ));
        check_schema(SchemaOperation::Evidence, "cli_read_json", &cli);
        assert_eq!(cli["citation"], citation);
        assert!(cli["provenance"]["warning"].is_null());
        let view = &cli["structure"];
        check_source(view, source.as_bytes(), projection);
        assert_eq!(view["extractor_version"], captures[i]["extractor_version"]);
        for cell in check_cells(view, projection, 3, &[expected, "19", "83"]) {
            let quote = range(cell);
            if quote.is_empty() {
                assert!(cell["citation"].is_null());
                continue;
            }
            let cite = format!("{citation}@{}..{}", quote.start, quote.end);
            assert_eq!(cell["citation"], cite);
            let replay = success(evidence(&state, &["read", &cite, "--verify-blob"]));
            assert_eq!(replay["citation"], cite);
            assert_eq!(replay["content"], cell["text"]);
        }
        hashes.push(view["structure_sha256"].clone());

        let reply = client
            .call_tool(
                i + 2,
                "pleb_evidence",
                json!({"action":"read", "citation":citation, "structure":"1:3"}),
            )
            .await;
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let meta = page_meta(&reply["result"]);
        assert_eq!(meta["citation"], citation);
        assert_eq!(&meta["structure"], view);
        let fragment = format!("{citation}@0..1");
        let bad = evidence(&state, &["read", &fragment, "--structure", "1:3"]);
        assert_eq!(bad.status.code(), Some(6));
        assert!(bad.stdout.is_empty());
    }
    assert_ne!(hashes[0], hashes[1]);
    client.shutdown().await.unwrap();
    assert_eq!(success(evidence(&state, &["verify", "rates"]))["ok"], true);
}

// Keep outer bookkeeping internally consistent. An error must come from the
// archived relationship binding, not a stale record length or manifest hash.
fn replace_record(state: &TempStateDir, id: &str, record: &Value) {
    let root = state.join("evidence/rates");
    let path = root.join(format!("snapshots/{id}.json"));
    let manifest_path = root.join("manifest.json");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    let encoded = serde_json::to_vec(record).unwrap();
    let total = manifest["total_bytes"].as_u64().unwrap();
    let entry = &mut manifest["snapshots"][id];
    let old = entry["bytes_on_disk"].as_u64().unwrap();
    let new = old - std::fs::metadata(&path).unwrap().len() + encoded.len() as u64;
    entry["record_sha256"] = json!(sha256_hex(&encoded));
    entry["bytes_on_disk"] = json!(new);
    manifest["total_bytes"] = json!(total - old + new);
    std::fs::write(path, encoded).unwrap();
    std::fs::write(manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

#[test]
fn swapping_indexes_between_identical_projections_fails_after_outer_rehash() {
    let state = TempStateDir::new();
    let captures = paired_captures(&state);
    let [first, second] = captures
        .each_ref()
        .map(|c| c["snapshot_id"].as_str().unwrap());
    let load = |id| -> Value {
        let path = state.join(format!("evidence/rates/snapshots/{id}.json"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let mut original = load(first);
    let other = load(second);
    assert_eq!(original["schema_version"], 2);
    assert_ne!(original["structure"]["index"], other["structure"]["index"]);
    assert_ne!(
        original["structure"]["sha256"],
        other["structure"]["sha256"]
    );
    let citation = captures[0]["citation"].as_str().unwrap();
    let read = || {
        evidence(
            &state,
            &["read", citation, "--structure", "1:3", "--verify-blob"],
        )
    };
    // Positive control for exactly the same re-encoding and accounting process.
    replace_record(&state, first, &original);
    assert_eq!(success(read())["structure"]["status"], "available");
    original["structure"] = other["structure"].clone();
    replace_record(&state, first, &original);
    let failed = read();
    assert_eq!(failed.status.code(), Some(8));
    assert!(failed.stdout.is_empty());
    let error: Value = serde_json::from_slice(&failed.stderr).unwrap();
    assert_eq!(error["kind"], "integrity_mismatch");
}

#[cfg(unix)]
#[test]
fn legacy_capture_has_no_archived_relationships_and_remains_byte_identical() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    let state = TempStateDir::new();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/evidence_v0_10_0");
    let mut files = vec![];
    for part in ["", ".locks", "legacy", "legacy/blobs", "legacy/snapshots"] {
        let destination = state.join("evidence").join(part);
        std::fs::create_dir(&destination).unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o700)).unwrap();
        for entry in std::fs::read_dir(fixture.join(part)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                let bytes = std::fs::read(entry.path()).unwrap();
                let path = state.write_private_file(destination.join(entry.file_name()), &bytes);
                files.push((path, bytes));
            }
        }
    }
    let cite = "cite:legacy/ev_16c20a5ebc48133c#doc";
    let read = success(evidence(
        &state,
        &["read", cite, "--structure", "tables", "--verify-blob"],
    ));
    assert_eq!(read["structure"]["status"], "unarchived");
    assert!(read["structure"]["row"].is_null());
    assert_eq!(read["citation"], cite);
    for (path, bytes) in files {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}

fn two_page_pdf(cover: &str, operators: &str) -> Vec<u8> {
    // Replace only page 2's fixed-size stream. The /Length and xref stay valid.
    let mut pdf = common::build_minimal_text_pdf(&[cover, &" ".repeat(1024)]);
    let start = pdf.windows(8).rposition(|s| s == b"\nstream\n").unwrap() + 8;
    let len = pdf[start..]
        .windows(10)
        .position(|s| s == b"\nendstream")
        .unwrap();
    let stream = &mut pdf[start..start + len];
    stream.fill(b' ');
    stream[..operators.len()].copy_from_slice(operators.as_bytes());
    pdf
}

fn layout_pdf() -> Vec<u8> {
    // Separate PDF text operators at measured coordinates, without table tags.
    use std::fmt::Write;
    let mut writer = String::new();
    for (y, row) in [
        (720, ["Engine", "Latency", "Throughput"]),
        (696, ["Turbo-A", "14 ms", "920 MB/s"]),
        (676, ["Turbo-B", "29 ms", "410 MB/s"]),
    ] {
        for (x, text) in [54, 220, 380].into_iter().zip(row) {
            writeln!(writer, "BT /F1 12 Tf {x} {y} Td ({text}) Tj ET").unwrap();
        }
    }
    two_page_pdf("Results overview", &writer)
}

#[test]
fn aligned_pdf_quotes_are_page_bound_inferences_without_declared_headers() {
    let state = TempStateDir::new();
    let pdf = layout_pdf();
    let projection = default_projection(&state, &pdf, "application/pdf");
    assert!(projection.contains("Results overview") && projection.contains("Turbo-B"));
    let read = |bytes: &[u8], selector| {
        let reply = success(extract(
            &state,
            bytes,
            "application/pdf",
            &["--structure", selector],
        ));
        reply["structure"].clone()
    };
    let inventory = read(&pdf, "tables");
    check_source(&inventory, &pdf, &projection);
    assert_eq!(inventory["tables"].as_array().unwrap().len(), 1);
    let summary = &inventory["tables"][0];
    assert_eq!(summary["origin"], "inferred_pdf_layout");
    assert_eq!(summary["page"], 2);
    assert!(!projection[range(summary)].contains("overview"));
    let view = read(&pdf, "1:3");
    for cell in check_cells(&view, &projection, 3, &["Turbo-B", "29 ms", "410 MB/s"]) {
        assert_eq!(cell["role"], "data");
        assert_ne!(cell["declared_headers"], true);
        assert!(range(summary).contains(&range(cell).start));
    }
    let narrative =
        common::build_minimal_text_pdf(&["Turbo-B took 29 ms and transferred 410 MB/s."]);
    assert_eq!(read(&narrative, "tables")["status"], "none");
}

#[tokio::test]
async fn core_fetch_advertises_and_reads_the_requested_row() {
    use pleb::context::{McpProfile, RuntimeContext};
    let state = TempStateDir::new();
    let mut config = common::test_runtime_config(state.path());
    config.mcp_profile = McpProfile::Core;
    config.allow_local_mcp_batch_for_tests = true;
    let mut mcp =
        McpTestClient::spawn_io(std::sync::Arc::new(RuntimeContext::new(config).unwrap()));
    mcp.initialize(1, "2025-11-25").await;
    let list = mcp
        .send(&common::jsonrpc_request(2, "tools/list", json!({})))
        .await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let fetch = tools.iter().find(|t| t["name"] == "pleb_fetch").unwrap();
    let property = &fetch["inputSchema"]["properties"]["structure"];
    assert_eq!(property["type"], "string");
    assert!(property["description"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty()));
    let server = MockHttpServer::spawn(|_| MockHttpResponse::html(PLAN)).await;
    let url = server.url("/limits");
    let response = mcp
        .call_tool(3, "pleb_fetch", json!({"url":url, "structure":"1:3"}))
        .await;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let meta = page_meta(&response["result"]);
    let projection = default_projection(&state, PLAN.as_bytes(), "text/html");
    check_source(&meta["structure"], PLAN.as_bytes(), &projection);
    check_cells(&meta["structure"], &projection, 3, &["βéta 🚲", "19", "83"]);
    let malformed = mcp
        .call_tool(4, "pleb_fetch", json!({"url":url,"structure":"0:3"}))
        .await;
    assert_eq!(malformed["error"]["code"], -32602, "{malformed}");
    mcp.shutdown().await.unwrap();
}

fn check_join_focus(meta: &Value, text: &str) {
    assert!(
        matches!(
            meta["focus_outcome"].as_str(),
            Some("ranked" | "missing_literal")
        ),
        "{meta}"
    );
    assert!(
        text.contains("Amber seal 5729") && text.contains("micro-") && text.contains("scopy"),
        "{text}"
    );
    assert!(!text.contains("microscopy"));
    assert!(text.len() <= 160);
}

#[tokio::test]
async fn pdf_word_join_ranks_original_page_without_manufacturing_literal_hits() {
    let state = TempStateDir::new();
    let cover = "Unrelated background about storage and specimen collection. ".repeat(5);
    let lines = concat!(
        "BT /F1 12 Tf 54 720 Td (The station logged 86 specimens during micro-) Tj ET\n",
        "BT /F1 12 Tf 54 704 Td (scopy. Amber seal 5729 applies.) Tj ET\n"
    );
    let pdf = two_page_pdf(&cover, lines);
    let projection = default_projection(&state, &pdf, "application/pdf");
    assert!(!projection.contains("microscopy"));
    assert!(projection.find("micro-").unwrap() > 160);
    let literal = success(extract(
        &state,
        &pdf,
        "application/pdf",
        &["--find", "microscopy"],
    ));
    assert_eq!(literal["find_result"]["total_matches"], 0);
    assert_eq!(literal["find_result"]["certified_absent"], true);
    assert_eq!(literal["find_result"]["complete"], true);
    let focused = success(extract(
        &state,
        &pdf,
        "application/pdf",
        &["--focus", "microscopy", "--max-bytes", "160"],
    ));
    check_join_focus(&focused, focused["content"].as_str().unwrap());

    let body = pdf.clone();
    let server =
        MockHttpServer::spawn(move |_| MockHttpResponse::ok("application/pdf", &body)).await;
    let reply = mcp_fixture_call(mcp_tool_call(2, "pleb_fetch", json!({
        "url":server.url("/stations.pdf"),"focus":"microscopy","max_bytes":160,"render":"cronet"
    })), true).await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    check_join_focus(
        &page_meta(&reply["result"]),
        common::page_text(&reply["result"]),
    );

    let imported = |bytes: Vec<u8>| {
        success(
            PlebCmd::new(state.path())
                .args([
                    "--json",
                    "evidence",
                    "import",
                    "stations",
                    "-",
                    "--content-type",
                    "application/pdf",
                ])
                .stdin(bytes)
                .output(),
        )
    };
    let original = imported(pdf);
    imported(two_page_pdf(&cover, &lines.replace("micro-", "micro")));
    let result = success(evidence(&state, &["search", "stations", "microscopy"]));
    assert_eq!(result["match_outcome"], "matched", "{result}");
    assert_eq!(result["total_matches"], 1);
    let hit = &result["matches"][0];
    assert_eq!(hit["locator"], "page:2");
    assert_eq!(hit["snapshot_id"], original["snapshot_id"]);
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(
        !snippet.contains("microscopy") && snippet.contains("micro-") && snippet.contains("scopy")
    );
    let cited = hit["snippet_citation"].as_str().unwrap();
    let replay = success(evidence(&state, &["read", cited, "--verify-blob"]));
    assert_eq!(replay["citation"], cited);
    assert_eq!(replay["content"], snippet);
    assert_eq!(
        replay["provenance"]["projected_sha256"],
        sha256_hex(projection.as_bytes())
    );
}

#[test]
fn repeated_spans_report_incomplete_inventory_without_false_absence() {
    use std::fmt::Write;
    let state = TempStateDir::new();
    let build = |groups| {
        let mut source = String::from("<main><table>");
        for n in 0..groups {
            write!(
                source,
                "<tr><td rowspan='32' colspan='32'>Span {n}</td><td>Start {n}</td></tr>"
            )
            .unwrap();
            source.push_str(&"<tr><td>Next</td></tr>".repeat(31));
        }
        source.push_str("</table><p>Verified tail</p></main>");
        source
    };
    // The two inputs straddle the 65,536 logical slot limit. Both have
    // fewer than 2,100 source cells and are well below the row limit.
    let within = build(62);
    let projection = default_projection(&state, within.as_bytes(), "text/html");
    let view = &html(&state, &within, "1:1984")["structure"];
    let cells = check_cells(view, &projection, 1984, &["Span 61", "Next"]);
    assert_eq!(cells[0]["row_span"], 32);
    assert_eq!(cells[0]["column_span"], 32);
    assert_eq!(cells[1]["column"], 33);
    let over = build(63);
    for selector in ["tables", "1:2016"] {
        let result = html(&state, &over, selector);
        let view = &result["structure"];
        assert_eq!(view["status"], "partial", "{view}");
        assert!(view["row"].is_null());
        assert!(view["reason"].as_str().is_some_and(|s| !s.is_empty()));
        assert_ne!(view["certified_absent"], true);
        assert_eq!(view["acquired_sha256"], sha256_hex(over.as_bytes()));
        assert!(serde_json::to_vec(&result).unwrap().len() < 8192);
    }
    // An incomplete relationship index need not truncate the plain text.
    let found = success(extract(
        &state,
        over.as_bytes(),
        "text/html",
        &["--find", "Verified tail"],
    ));
    assert_eq!(found["find_result"]["total_matches"], 1);
}

fn dispatch_chart(first: &str, second: &str) -> String {
    use std::fmt::Write;
    let mut source = String::from(
        "<main><h1>Dispatch chart</h1><table><tr><th>Garden</th><th>Shift</th><th>Permit</th></tr>",
    );
    for (group, permit) in [(first, "641"), (second, "997")] {
        write!(
            source,
            "<tr><th scope='row' rowspan='10'>{group}</th><td>sunrise</td><td>AA3</td></tr>"
        )
        .unwrap();
        for n in 0..8 {
            write!(
                source,
                "<tr><td>daylight checkpoint {n}</td><td>regular shift</td></tr>"
            )
            .unwrap();
        }
        write!(source, "<tr><td>midnight</td><td>{permit}</td></tr>").unwrap();
    }
    source.push_str("</table></main>");
    source
}

fn check_dispatch(text: &str, expected: &str, other: &str) {
    assert!(
        text.contains("midnight") && text.contains(expected) && !text.contains(other),
        "{text}"
    );
}

#[test]
fn focus_selects_the_row_in_the_requested_group_when_labels_swap() {
    let state = TempStateDir::new();
    for (first, second, selector, row, permit, other) in [
        ("Rose", "Orchid", "1:21", 21, "997", "641"),
        ("Orchid", "Rose", "1:11", 11, "641", "997"),
    ] {
        let source = dispatch_chart(first, second);
        let projection = default_projection(&state, source.as_bytes(), "text/html");
        let view = &html(&state, &source, selector)["structure"];
        check_cells(view, &projection, row, &["Orchid", "midnight", permit]);
        let result = success(extract(
            &state,
            source.as_bytes(),
            "text/html",
            &["--focus", "Orchid midnight", "--max-bytes", "160"],
        ));
        let text = result["content"].as_str().unwrap();
        assert!(text.len() <= 160);
        check_dispatch(text, permit, other);
    }
}

#[test]
fn evidence_group_search_returns_a_contiguous_verifiable_row_snippet() {
    for (first, second, permit, other) in [
        ("Rose", "Orchid", "997", "641"),
        ("Orchid", "Rose", "641", "997"),
    ] {
        let state = TempStateDir::new();
        let source = dispatch_chart(first, second);
        let projection = default_projection(&state, source.as_bytes(), "text/html");
        let summary = success(
            PlebCmd::new(state.path())
                .args([
                    "--json",
                    "evidence",
                    "import",
                    "gardens",
                    "-",
                    "--content-type",
                    "text/html",
                ])
                .stdin(source.as_bytes())
                .output(),
        );
        let result = success(evidence(
            &state,
            &["search", "gardens", "Orchid midnight", "--max-bytes", "130"],
        ));
        assert_eq!(result["match_outcome"], "matched");
        let hit = &result["matches"][0];
        assert_eq!(hit["snapshot_id"], summary["snapshot_id"]);
        let text = hit["snippet"].as_str().unwrap();
        assert!(text.len() <= 130 && projection.contains(text), "{text}");
        check_dispatch(text, permit, other);
        let citation = hit["snippet_citation"].as_str().unwrap();
        let read = success(evidence(&state, &["read", citation, "--verify-blob"]));
        assert_eq!(read["citation"], citation);
        assert_eq!(read["content"], text);
    }
}

#[test]
fn rowgroup_boundaries_control_inferred_labels_on_live_and_archived_rows() {
    let state = TempStateDir::new();
    success(evidence(
        &state,
        &["init", "rates", "--mcp-access", "read-only"],
    ));
    let mut projections = std::collections::BTreeSet::new();
    let mut indexes = std::collections::BTreeSet::new();
    for (boundary, group_applies) in [("", true), ("</tbody><tbody>", false)] {
        let source = format!(
            "<main><h1>Rates</h1><table><thead><tr><th scope=col>Plan</th><th scope=col>Fee</th></tr></thead>\
             <tbody><tr><th scope=rowgroup>North</th><td>7</td></tr>{boundary}\
             <tr><td>Pro</td><td>12</td></tr></tbody></table></main>"
        );
        let projection = default_projection(&state, source.as_bytes(), "text/html");
        let live = html(&state, &source, "1:3");
        let saved = capture(&state, &source);
        let citation = saved["citation"].as_str().unwrap();
        let archived = success(evidence(
            &state,
            &["read", citation, "--structure", "1:3", "--verify-blob"],
        ));
        for response in [&live, &archived] {
            let view = &response["structure"];
            check_source(view, source.as_bytes(), &projection);
            let cells = check_cells(view, &projection, 3, &["Pro", "12"]);
            inferred(&cells[0], if group_applies { &[1, 3] } else { &[1] });
            inferred(&cells[1], if group_applies { &[2, 3] } else { &[2] });
            let body = response["content"].as_str().unwrap();
            let fee = body.lines().find(|line| line.contains("Fee")).unwrap();
            assert!(fee.contains("12"), "{body}");
            assert_eq!(fee.contains("North"), group_applies, "{body}");
            assert_eq!(body.contains("North"), group_applies, "{body}");
            assert_eq!(
                view["structure_sha256"],
                live["structure"]["structure_sha256"]
            );
        }
        projections.insert(projection);
        indexes.insert(
            live["structure"]["structure_sha256"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    assert_eq!(projections.len(), 1);
    assert_eq!(indexes.len(), 2);
}

fn inferred(cell: &Value, expected: &[u64]) {
    assert_ne!(cell["declared_headers"], true, "{cell}");
    let mut actual = cell["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i.as_u64().unwrap())
        .collect::<Vec<_>>();
    actual.sort_unstable();
    assert_eq!(actual, expected, "{cell}");
}

#[test]
fn colgroup_membership_and_lower_labels_survive_duplicate_cell_text() {
    let state = TempStateDir::new();
    let groups = "<colgroup span=2></colgroup><colgroup><col><col></colgroup>";
    let single = "<tr><th scope=colgroup>North</th><th scope=col>Fee</th>\
                      <th scope=colgroup>South</th><th scope=col>Fee</th></tr>";
    let stacked = "<tr><th scope=colgroup colspan=2>North</th><th scope=colgroup colspan=2>South</th></tr>\
                   <tr><th scope=col>Plan</th><th scope=col>Fee</th><th scope=col>Plan</th><th scope=col>Fee</th></tr>";
    for (headers, row, north, south) in [(single, 2, [1, 2], [3, 4]), (stacked, 3, [1, 4], [2, 6])]
    {
        let source = format!(
            "<main><h1>Fees</h1><table>{groups}<thead>{headers}</thead>\
             <tbody><tr><td>Pro</td><td>12</td><td>Pro</td><td>42</td></tr></tbody></table></main>"
        );
        let projection = default_projection(&state, source.as_bytes(), "text/html");
        let reply = html(&state, &source, &format!("1:{row}"));
        let view = &reply["structure"];
        check_source(view, source.as_bytes(), &projection);
        let cells = check_cells(view, &projection, row, &["Pro", "12", "Pro", "42"]);
        inferred(&cells[1], &north);
        inferred(&cells[3], &south);
        assert!(range(&cells[0]).end < range(&cells[2]).start);
        let body = reply["content"].as_str().unwrap();
        for (region, other, value) in [("North", "South", "12"), ("South", "North", "42")] {
            assert!(
                body.lines().any(|line| line.contains("Fee")
                    && line.contains(region)
                    && !line.contains(other)
                    && line.split_whitespace().any(|part| part == value)),
                "{body}"
            );
        }
    }
}

#[test]
fn ambiguous_group_scopes_cannot_be_graded_as_complete_rows() {
    let state = TempStateDir::new();
    for source in [
        "<table><tr><th scope=colgroup>North</th><th>Fee</th></tr><tr><td>Pro</td><td>12</td></tr></table>",
        "<table><colgroup span=1></colgroup><colgroup span=1></colgroup>\
         <tr><th scope=colgroup colspan=2>North</th></tr><tr><td>Pro</td><td>12</td></tr></table>",
        "<table><tbody><tr><th scope=rowgroup rowspan=2>North</th><td>7</td></tr></tbody>\
         <tbody><tr><td>12</td></tr></tbody></table>",
    ] {
        let reply = html(&state, &format!("<main><h1>Fees</h1>{source}</main>"), "1:2");
        let view = &reply["structure"];
        assert_eq!(view["status"], "partial", "{view}");
        assert!(view["row"].is_null(), "{view}");
        assert_ne!(view["certified_absent"], true);
    }
}

#[test]
fn ordinary_th_in_a_data_row_never_becomes_a_header_for_later_plans() {
    let state = TempStateDir::new();
    for tag in ["td", "th"] {
        let source = format!(
            "<main><h1>Rates</h1><table><tr><th>Plan</th><th>Fee</th></tr>\
             <tr><th>Basic</th><td>12</td></tr><tr><{tag}>Pro</{tag}><td>42</td></tr></table></main>"
        );
        let projection = default_projection(&state, source.as_bytes(), "text/html");
        let reply = html(&state, &source, "1:3");
        let cells = check_cells(&reply["structure"], &projection, 3, &["Pro", "42"]);
        if tag == "td" {
            inferred(&cells[0], &[1]);
        }
        assert!(!cells[0]["headers"].as_array().unwrap().contains(&json!(3)));
        inferred(&cells[1], if tag == "th" { &[2, 5] } else { &[2] });
        assert!(!reply["content"].as_str().unwrap().contains("Basic"));
    }
}

#[test]
fn cyclic_header_context_withholds_the_whole_requested_row() {
    let state = TempStateDir::new();
    let source = concat!(
        "<main><h1>Cycle</h1><table><tr>",
        "<th id=a headers=b>Group</th><th id=b headers=a>Price</th>",
        "<th id=c>Other</th></tr>",
        "<tr><td headers=a>Alpha</td><td headers=b>Beta</td>",
        "<td headers=c>Gamma</td></tr></table></main>"
    );
    let projection = default_projection(&state, source.as_bytes(), "text/html");
    for selector in ["1:1", "1:2"] {
        let reply = html(&state, source, selector);
        let view = &reply["structure"];
        check_source(view, source.as_bytes(), &projection);
        assert_eq!(view["status"], "partial", "{view}");
        assert_eq!(view["reason"], "header_cycle");
        assert!(view["row"].is_null());
        let rendered = reply["content"].as_str().unwrap();
        for value in ["Alpha", "Beta", "Gamma"] {
            assert!(!rendered.contains(value), "{rendered}");
        }
    }
    let acyclic = source.replace("id=a headers=b", "id=a");
    let valid = html(&state, &acyclic, "1:2");
    assert_eq!(valid["structure"]["status"], "available");
    assert_eq!(
        valid["structure"]["row"]["cells"].as_array().unwrap().len(),
        3
    );
}

#[test]
fn empty_header_declaration_disables_inference_only_for_the_declaring_cell() {
    let state = TempStateDir::new();
    let implicit = concat!(
        "<main><h1>Rates</h1><table><tr><th id=a>First</th><th id=b>Second</th></tr>",
        "<tr><td>12</td><td>42</td></tr></table></main>"
    );
    let projection = default_projection(&state, implicit.as_bytes(), "text/html");
    let ordinary = html(&state, implicit, "1:2");
    let view = &ordinary["structure"];
    let cells = check_cells(view, &projection, 2, &["12", "42"]);
    assert_eq!(cells[0]["headers"], json!([1]));
    assert_ne!(cells[0]["declared_headers"], true);
    for attr in [r#"headers="""#, r#"headers="  ""#, "headers"] {
        let explicit = implicit.replace("<td>12", &format!("<td {attr}>12"));
        assert_eq!(
            default_projection(&state, explicit.as_bytes(), "text/html"),
            projection
        );
        let selected = html(&state, &explicit, "1:2");
        let empty = &selected["structure"];
        check_source(empty, explicit.as_bytes(), &projection);
        assert_ne!(empty["structure_sha256"], view["structure_sha256"]);
        let cells = check_cells(empty, &projection, 2, &["12", "42"]);
        assert_eq!(cells[0]["headers"], json!([]));
        assert_eq!(cells[0]["declared_headers"], true);
        assert_eq!(cells[1]["headers"], json!([2]));
        assert_ne!(cells[1]["declared_headers"], true);
        let text = selected["content"].as_str().unwrap();
        assert!(!text.contains("First"), "{text}");
        assert!(text.contains("Second"), "{text}");
    }
}

#[test]
fn duplicate_headers_require_their_declared_parents_even_when_columns_swap() {
    let state = TempStateDir::new();
    let mut projections = std::collections::BTreeSet::new();
    let mut indexes = std::collections::BTreeSet::new();
    for (left, right) in [("usprice", "euprice"), ("euprice", "usprice")] {
        let source = format!(
            r#"<main><h1>Rates</h1><table><thead>
            <tr><th id="us">US</th><th id="eu">EU</th></tr>
            <tr><th id="usprice" headers="us">Price</th><th id="euprice" headers="eu">Price</th></tr>
            </thead><tbody>
            <tr><td headers="{left}">12</td><td headers="{right}">42</td></tr>
            </tbody></table></main>"#
        );
        let projection = default_projection(&state, source.as_bytes(), "text/html");
        let reply = html(&state, &source, "1:3");
        let view = &reply["structure"];
        check_source(view, source.as_bytes(), &projection);
        let cells = check_cells(view, &projection, 3, &["12", "42"]);
        let context = view["row"]["context"].as_array().unwrap();
        assert_eq!(context.len(), 4);
        let header = |index: u64| context.iter().find(|c| c["index"] == index).unwrap();
        assert_eq!(header(1)["text"], "US");
        assert_eq!(header(2)["text"], "EU");
        let positions: Vec<_> = projection.match_indices("Price").collect();
        assert_eq!(positions.len(), 2);
        for (i, (position, _)) in positions.into_iter().enumerate() {
            let price = header(i as u64 + 3);
            assert_eq!(price["text"], "Price");
            assert_eq!(price["headers"], json!([i + 1]));
            assert_eq!(price["declared_headers"], true);
            assert_eq!(range(price), position..position + "Price".len());
        }
        let text = reply["content"].as_str().unwrap();
        for (cell, key) in cells.iter().zip([left, right]) {
            let (index, region, other) = if key == "usprice" {
                (3, "US", "EU")
            } else {
                (4, "EU", "US")
            };
            assert_eq!(cell["headers"], json!([index]));
            assert_eq!(cell["declared_headers"], true);
            let value = cell["text"].as_str().unwrap();
            assert!(
                text.lines()
                    .any(|line| line.split_whitespace().any(|part| part == value)
                        && line.contains("Price")
                        && line.contains(region)
                        && !line.contains(other)),
                "{text}"
            );
        }
        projections.insert(projection);
        indexes.insert(view["structure_sha256"].as_str().unwrap().to_owned());
    }
    assert_eq!(projections.len(), 1);
    assert_eq!(indexes.len(), 2);
}

#[test]
fn second_table_aria_quotes_never_borrow_equal_text_from_the_first() {
    let state = TempStateDir::new();
    let source = concat!(
        "<main><h1>運行</h1><table><tr><th>City</th><th>Rate</th></tr>",
        "<tr><th scope=row>Nantes</th><td>71</td></tr></table><h2>Regional</h2>",
        "<div role=grid aria-rowcount=2 aria-colcount=2><div role=rowgroup>",
        "<div role=row aria-rowindex=1><span role=columnheader>City</span>",
        "<span role=columnheader>Rate</span></div><div role=row aria-rowindex=2>",
        "<span role=rowheader>鹿児島</span><span role=gridcell aria-colindex=2>71</span>",
        "</div></div></div></main>"
    );
    let projection = default_projection(&state, source.as_bytes(), "text/html");
    let inventory = &html(&state, source, "tables")["structure"];
    let tables = inventory["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 2);
    assert_eq!(tables[0]["origin"], "html_table");
    assert_eq!(tables[1]["origin"], "aria_table");
    let first = range(&tables[0]);
    let second = range(&tables[1]);
    assert!(first.end <= second.start);
    let view = &html(&state, source, "2:2")["structure"];
    check_source(view, source.as_bytes(), &projection);
    assert_eq!(view["row"]["table"], 2);
    assert_eq!(view["status"], "available");
    let row = &view["row"];
    assert_eq!(row["cells"][0]["text"], "鹿児島");
    assert_eq!(row["cells"][0]["role"], "row_header");
    assert_eq!(row["cells"][1]["text"], "71");
    assert_eq!(row["cells"][1]["headers"], json!([2, 3]));
    assert_ne!(row["cells"][1]["declared_headers"], true);
    for field in ["cells", "context"] {
        for cell in row[field].as_array().unwrap() {
            let quote = range(cell);
            assert!(second.start <= quote.start && quote.end <= second.end);
            assert_eq!(cell["text"], &projection[quote]);
        }
    }
    for altered in [
        source.replace("aria-rowindex=2", "aria-rowindex=5"),
        source.replace("role=gridcell", "role=gridcell hidden"),
    ] {
        let view = &html(&state, &altered, "2:2")["structure"];
        assert_eq!(view["status"], "partial");
        assert!(view["row"].is_null());
        let first = &html(&state, &altered, "1:2")["structure"];
        assert_eq!(first["status"], "partial");
        assert_eq!(first["row"]["cells"][0]["text"], "Nantes");
    }
    let invalid_first = source.replace("<td>71</td>", "<td aria-colindex=5>71</td>");
    assert_eq!(
        default_projection(&state, invalid_first.as_bytes(), "text/html"),
        projection
    );
    let unindexed = success(extract(&state, invalid_first.as_bytes(), "text/html", &[]));
    assert!(unindexed["warning"]
        .as_str()
        .unwrap()
        .contains("--structure tables"));
    let first = &html(&state, &invalid_first, "1:2")["structure"];
    assert_eq!(first["status"], "partial");
    assert!(
        first["row"].is_null(),
        "cannot substitute the visible second table for the first"
    );
}

#[test]
fn newer_header_block_masks_only_the_same_extent_after_data() {
    let state = TempStateDir::new();
    let source = "<main><h1>Windows</h1><table>\
        <tr><th colspan=2 scope=col>Region</th></tr>\
        <tr><th>Old time</th><th>Old price</th></tr>\
        <tr><td>morning</td><td>7</td></tr>\
        <tr><th>New time</th><th>New price</th></tr>\
        <tr><td>night</td><td>14</td></tr></table></main>";
    let response = html(&state, source, "1:5");
    let cells = check_cells(
        &response["structure"],
        &default_projection(&state, source.as_bytes(), "text/html"),
        5,
        &["night", "14"],
    );
    inferred(&cells[0], &[1, 6]);
    inferred(&cells[1], &[1, 7]);
    assert!(!response["content"].as_str().unwrap().contains("Old"));
}

#[test]
fn empty_headers_do_not_provide_labels_and_explicit_references_suppress_inference() {
    let state = TempStateDir::new();
    let source = "<main><h1>Values</h1><table>\
        <tr><th id=empty></th><th>Total</th></tr>\
        <tr><td>low</td><td headers=empty>7</td></tr></table></main>";
    let response = html(&state, source, "1:2");
    let cells = check_cells(
        &response["structure"],
        &default_projection(&state, source.as_bytes(), "text/html"),
        2,
        &["low", "7"],
    );
    inferred(&cells[0], &[]);
    assert_eq!(cells[1]["declared_headers"], true);
    assert_eq!(cells[1]["headers"], json!([]));
}

#[tokio::test]
async fn tiny_focus_returns_a_pinned_structured_retry_instead_of_a_broken_cell() {
    let state = TempStateDir::new();
    let source = dispatch_chart("Orchid", "Rose");
    let digest = sha256_hex(source.as_bytes());
    let expected = html(&state, &source, "1:11");
    let bytes = expected["content"].as_str().unwrap().len();
    let mut client = McpTestClient::spawn_cmd(PlebCmd::new(state.path()).arg("mcp"));
    client.initialize(1, "2025-06-18").await;
    for limit in [8, 24] {
        let size = limit.to_string();
        let args = ["--focus", "Orchid midnight", "--max-bytes", &size];
        let plain = PlebCmd::new(state.path())
            .args(["extract", "-", "--content-type", "text/html"])
            .args(args)
            .stdin(source.as_bytes())
            .output();
        assert!(plain.status.success());
        assert!(plain.stdout.len() <= limit);
        let cue = String::from_utf8(plain.stderr).unwrap();
        for tip in [
            "--structure 1:11".to_owned(),
            format!("--max-bytes {bytes}"),
            format!("--expect-sha256 {digest}"),
        ] {
            assert!(cue.contains(&tip), "{cue}");
        }
        let cli = success(extract(&state, source.as_bytes(), "text/html", &args));
        let reply = client
            .call_tool(
                limit,
                "pleb_extract",
                json!({
                    "content": source, "content_type":"text/html",
                    "focus": "Orchid midnight", "max_bytes":limit
                }),
            )
            .await;
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{reply}");
        assert!(common::page_text(result).len() <= limit);
        let meta = page_meta(result);
        for row in [&cli, &meta] {
            assert_eq!(row["truncated"], true);
            assert!(row["next_offset"].is_null());
            let view = &row["structure"];
            assert_eq!(view["selector"], "1:11");
            assert_eq!(view["reason"], "max_bytes");
            assert_eq!(view["required_bytes"], bytes);
            assert_eq!(view["acquired_sha256"], digest);
            assert!(view["row"].is_null());
        }
        assert!(!cli["content"].as_str().unwrap().contains("Orchid"));
        let view = &meta["structure"];
        let replay = client.call_tool(limit + 1, "pleb_extract", json!({
            "content":source, "content_type":"text/html", "expected_sha256":view["acquired_sha256"],
            "structure":view["selector"], "max_bytes":view["required_bytes"]
        })).await;
        assert_eq!(
            common::page_text(&replay["result"]),
            expected["content"].as_str().unwrap()
        );
    }
    client.shutdown().await.unwrap();
}
