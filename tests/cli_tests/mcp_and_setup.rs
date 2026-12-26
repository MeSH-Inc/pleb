use crate::common::{initialize_request, page_meta, page_text, page_texts, send_rpc, TempStateDir};

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::mcp::serve_io;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

pub(super) async fn spawn_mcp_test_origin() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let resp: Vec<u8> = match path {
                    "/doc" => {
                        let body = "<html><head><title>MCP Guide</title></head><body><main><h1>MCP Guide</h1><p>Clean markdown via local fetch.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .into_bytes()
                    }
                    "/footer-doc" => {
                        let body = "<html><head><title>Terms</title><meta name=\"description\" content=\"meta-secret-token\"></head><body><main><h1>Terms</h1><p>Standard service terms apply.</p></main><footer><p>footer-edition-2026</p></footer></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .into_bytes()
                    }
                    "/diagram-page" => {
                        let body = "<html><head><title>Architecture</title></head><body><main><h1>Architecture</h1><p>System pipeline overview.</p><img src=\"/diagram.png\" width=\"640\" height=\"480\" alt=\"Architecture diagram\"></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .into_bytes()
                    }
                    "/diagram.png" => {
                        let png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc\x00\x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            png.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(png);
                        out
                    }
                    "/large" => {
                        let paragraphs: String = (0..4000)
                            .map(|i| format!("<p>Paragraph {i} carries enough prose to exceed the document budget.</p>"))
                            .collect();
                        let body = format!("<html><head><title>Large</title></head><body><main><h1>Large</h1>{paragraphs}</main></body></html>");
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .into_bytes()
                    }
                    path if path.starts_with("/search?") => {
                        let body = r#"{"results": [{"title": "Rust", "url": "https://example.com/rust-manual", "content": "Manual"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .into_bytes()
                    }
                    "/waf" => concat!(
                        "HTTP/1.1 403 Forbidden\r\n",
                        "Content-Type: text/html\r\n",
                        "Server: cloudflare\r\n",
                        "CF-Ray: abc123-SJC\r\n",
                        "Content-Length: 9\r\n",
                        "Connection: close\r\n\r\n",
                        "Forbidden"
                    )
                    .as_bytes()
                    .to_vec(),
                    _ => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    format!("http://{addr}")
}

#[tokio::test]
async fn mcp_initialize_list_fetch_block_diagnostics_and_status() {
    let base = spawn_mcp_test_origin().await;
    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(state_dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );

    // Part A: in-process serve_io over duplex pipes.
    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);

    let ctx_server = Arc::clone(&ctx);
    let server_task = tokio::spawn(async move {
        serve_io(ctx_server, BufReader::new(server_in), server_out)
            .await
            .unwrap();
    });

    let mut writer = client_out;
    let mut reader = BufReader::new(client_in);

    // 1. initialize negotiates protocolVersion.
    let init_resp = send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(1, "2025-03-26"),
    )
    .await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "pleb");

    // 2. notifications/initialized emits no response; ping returns {}.
    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    writer.flush().await.unwrap();
    let ping_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
    )
    .await;
    assert_eq!(ping_resp["id"], 2);
    assert_eq!(ping_resp["result"], json!({}));

    // 3. tools/list returns all 7 expected tools.
    let list_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
    )
    .await;
    let tool_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tool_names,
        vec![
            "pleb_fetch",
            "pleb_search",
            "pleb_crawl",
            "pleb_map",
            "pleb_extract",
            "pleb_evidence",
            "pleb_status"
        ]
    );

    // 4. pleb_fetch returns clean Markdown.
    let fetch_ok = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "url": format!("{base}/doc"), "render": "cronet" }
            }
        }),
    )
    .await;
    assert_eq!(fetch_ok["result"]["isError"], false);
    let ok_text = fetch_ok["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ok_text.contains("Title: MCP Guide"), "text={ok_text}");
    assert!(
        ok_text.contains("Clean markdown via local fetch."),
        "text={ok_text}"
    );

    // 5. pleb_fetch on 403 Cloudflare WAF returns isError: true with edge_waf_block.
    let fetch_waf = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "url": format!("{base}/waf"), "render": "cronet" }
            }
        }),
    )
    .await;
    assert_eq!(fetch_waf["result"]["isError"], true);
    let waf_text = fetch_waf["result"]["content"][0]["text"].as_str().unwrap();
    let waf_err: Value = serde_json::from_str(waf_text).unwrap();
    assert_eq!(waf_err["kind"], "blocked");
    assert_eq!(waf_err["block_reason"], "edge_waf_block");
    assert!(waf_err["error"].as_str().unwrap().contains("cloudflare"));

    // 6. pleb_status returns JSON transport readiness.
    let status_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "pleb_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(status_resp["result"]["isError"], false);
    let st: Value = serde_json::from_str(
        status_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st["cronet_enabled"], cfg!(feature = "cronet"));
    assert_eq!(st["cef_renderer"]["expected_protocol"], "v6-meta");
    assert!(st["search_providers"]["brave"]["configured"].is_boolean());
    assert!(st["agent_identity"]["web_bot_auth_enabled"].is_boolean());

    // 6b. MCP resource cue uses MCP arg names, manifest appends table, and stage_resources stages locally.
    let diag_default = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 61,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "url": format!("{base}/diagram-page"), "render": "cronet" }
            }
        }),
    )
    .await;
    assert_eq!(diag_default["result"]["isError"], false);
    let diag_default_text = diag_default["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let diagram_id = pleb::extract::resource_identifier(&format!("{base}/diagram.png"));
    assert!(
        diag_default_text.contains("resources=\"manifest\"")
            && diag_default_text.contains("stage_resources=\"<ids>\"")
            && diag_default_text.contains(&diagram_id),
        "expected MCP-native cue with deterministic diagram id {diagram_id}, got: {diag_default_text}"
    );
    assert!(
        !diag_default_text.contains("--stage-resources"),
        "MCP cue must not leak CLI flags: {diag_default_text}"
    );

    let diag_manifest = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 62,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/diagram-page"),
                    "render": "cronet",
                    "resources": "manifest"
                }
            }
        }),
    )
    .await;
    let diag_manifest_text = diag_manifest["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        diag_manifest_text.contains("## Linked Resources")
            && diag_manifest_text.contains(&format!("| {diagram_id} |"))
            && diag_manifest_text.contains("/diagram.png"),
        "manifest text={diag_manifest_text}"
    );

    let diag_staged = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 63,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/diagram-page"),
                    "render": "cronet",
                    "stage_resources": [diagram_id]
                }
            }
        }),
    )
    .await;
    assert_eq!(diag_staged["result"]["isError"], false);
    let diag_staged_text = diag_staged["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        diag_staged_text.contains(&format!("Staged: {diagram_id}=")),
        "expected Staged header line for {diagram_id}, got: {diag_staged_text}"
    );

    let diag_missing = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 64,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/diagram-page"),
                    "render": "cronet",
                    "stage_resources": ["r_deadbeef"]
                }
            }
        }),
    )
    .await;
    assert_eq!(diag_missing["result"]["isError"], false);
    let diag_missing_text = diag_missing["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        diag_missing_text.contains("Warning:")
            && diag_missing_text.contains("r_deadbeef")
            && diag_missing_text.contains("not found")
            && !diag_missing_text.contains("Staged:"),
        "drifted/unknown ID must warn cleanly without staging another resource, got: {diag_missing_text}"
    );

    // 7. Unknown tool -> -32602; unknown method -> -32601.
    let unknown_tool = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "nonexistent_tool", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(unknown_tool["error"]["code"], -32602);

    let unknown_method = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 8, "method": "resources/list" }),
    )
    .await;
    assert_eq!(unknown_method["error"]["code"], -32601);

    drop(writer);
    server_task.await.unwrap();

    // Part B: end-to-end `pleb --no-daemon mcp` subprocess over stdio.
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");
    let mut child = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["mcp", "--no-daemon"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let mut sub_in = child.stdin.take().unwrap();
    let mut sub_out = BufReader::new(child.stdout.take().unwrap());

    let sub_init = send_rpc(
        &mut sub_in,
        &mut sub_out,
        &initialize_request(10, "2025-06-18"),
    )
    .await;
    assert_eq!(sub_init["result"]["protocolVersion"], "2025-06-18");

    let sub_fetch = send_rpc(
        &mut sub_in,
        &mut sub_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "url": format!("{base}/doc"), "render": "cronet" }
            }
        }),
    )
    .await;
    assert_eq!(sub_fetch["result"]["isError"], false);
    assert!(page_text(&sub_fetch["result"]).contains("Clean markdown via local fetch."));

    drop(sub_in);
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
}

#[tokio::test]
async fn wave14_mcp_batch_preflight_and_offline_multi_projection() {
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, server_in) = tokio::io::duplex(4096);
    let (server_out, client_in) = tokio::io::duplex(4096);
    let server = tokio::spawn(serve_io(ctx, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_in);
    let url = "https://example.com/manual";
    let mut invalid = vec![
        (
            json!({"requests": [{"url": url, "no_cache": true}]}),
            "requests[0]",
        ),
        (
            json!({"requests": [{"url": url, "expected_sha256": "bad"}]}),
            "requests[0]",
        ),
        (
            json!({"requests": [{"url": url, "resource_kinds": ["video"]}]}),
            "requests[0]",
        ),
        (
            json!({"requests": [{"url": url, "sections": ["A", "B"]}], "format": "html"}),
            "requests[0]",
        ),
        (
            json!({"requests": [{"url": "http://127.0.0.1/"}]}),
            "requests[0]",
        ),
        (
            json!({"urls": [url], "expected_sha256": "f".repeat(64)}),
            "expected_sha256",
        ),
        (json!({"urls": [url], "render": "cef"}), "render"),
        (
            json!({"urls": [url], "wait_for_selector": "main"}),
            "wait_for_selector",
        ),
        (
            json!({"url": url, "section": "A"}),
            "unknown argument 'section'",
        ),
        (json!({"url": url, "sections": "A,B"}), "sections"),
        (json!({"url": url, "sections": ["A", " "]}), "section"),
        (
            json!({"url": url, "sections": ["A", "B"], "offset": 1}),
            "offset",
        ),
        (
            json!({"url": url, "sections": ["A", "B"], "focus": "query"}),
            "focus",
        ),
        (
            json!({"url": url, "sections": ["A", "B"], "outline": true}),
            "outline",
        ),
        (
            json!({"url": url, "resource_kinds": "diagram"}),
            "resource_kinds",
        ),
        (json!({"url": url, "expected_sha256": "bad"}), "SHA-256"),
    ];
    let mut trailing_invalid = vec![json!({"url": url}); 9];
    trailing_invalid.push(json!({"url": 10}));
    invalid.push((json!({"requests": trailing_invalid}), "requests[9]"));
    for (key, value) in [
        ("url", json!(url)),
        ("urls", json!([url])),
        ("offset", json!(0)),
        ("section", json!("A")),
        ("sections", json!(["A"])),
        ("outline", json!(false)),
        ("focus", json!("A")),
        ("max_bytes", json!(100)),
        ("metadata_only", json!(false)),
        ("expected_sha256", json!("f".repeat(64))),
        ("resource_kinds", json!(["diagram"])),
        ("render", json!("cef")),
        ("render", json!("cdp")),
        ("wait_for_selector", json!("main")),
        ("scroll", json!(1)),
        ("stage_resources", json!(["r_12345678"])),
        ("proxy", json!("http://127.0.0.1:8080")),
    ] {
        let mut arguments = json!({"requests": [{"url": url}]});
        arguments[key] = value;
        invalid.push((arguments, key));
    }
    for (index, (arguments, diagnostic)) in invalid.into_iter().enumerate() {
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({"jsonrpc": "2.0", "id": index, "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": arguments}}),
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{arguments}: {response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains(diagnostic),
            "{response}"
        );
    }

    let response = send_rpc(
        &mut writer, &mut reader,
        &json!({"jsonrpc": "2.0", "id": "extract", "method": "tools/call",
            "params": {"name": "pleb_extract", "arguments": {
                "url": url, "content_type": "text/html", "sections": ["A", "B"],
                "resource_kinds": ["diagram"],
                "content": r#"<html><body><main><h1>Manual</h1>
                    <h2>A</h2><p>First selected text.</p>
                    <figure><img src="/arch-diagram.png" alt="System diagram"><figcaption>System diagram</figcaption></figure>
                    <h2>B</h2><p>Second selected text.</p>
                    <h2>C</h2><p>Excluded body text.</p><a href="/data.csv">Download data</a>
                    </main></body></html>"#
            }}}),
    ).await;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    for expected in [
        "First selected text.",
        "Second selected text.",
        "Resources: 1 diagram",
        "arch-diagram.png",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    for excluded in [
        "Sections:",
        "Next-Offset:",
        "Excluded body text.",
        "/data.csv",
        "1 dataset",
    ] {
        assert!(!text.contains(excluded), "{text}");
    }

    drop(writer);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn mcp_extract_emits_discovery_and_pre_slice_sections_cues() {
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            daemon_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
            cef_renderer_executable: Some(dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(serve_io(ctx, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_in);

    let response = send_rpc(
        &mut writer,
        &mut reader,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    let tool_list = response["result"]["tools"].as_array().unwrap();
    for (name, operation) in [
        ("pleb_fetch", pleb::schema::SchemaOperation::Fetch),
        ("pleb_extract", pleb::schema::SchemaOperation::Extract),
    ] {
        assert!(tool_list.iter().any(|tool| tool["name"] == name));
        let catalog = pleb::schema::contract_catalog(operation);
        let description = catalog["mcp_input"]["properties"]["max_bytes"]["description"]
            .as_str()
            .unwrap();
        assert!(
            description.contains("262144") && description.contains("8000"),
            "{description}"
        );
    }

    let filler = "Architecture reference and documentation. ".repeat(350);
    let html = format!(
        r#"<html><head><title>Guide</title></head><body><main>
        <h1>Guide</h1><p>{filler}</p>
        <h2>Architecture</h2>
        <img src="/diagram.png" width="640" height="480" alt="Architecture diagram">
        <h2>Examples</h2>
        <div role="tablist">
            <button role="tab" aria-selected="true" aria-controls="python">Python</button>
            <button role="tab" aria-selected="false" aria-controls="rust">Rust</button>
        </div>
        <div role="tabpanel" id="python">Visible Python example.</div>
        <div role="tabpanel" id="rust" hidden>Hidden Rust example.</div>
        <form toolname="search_docs" tooldescription="Search documentation" action="/search">
            <input name="query"><button type="submit">Search</button>
        </form>
        </main></body></html>"#
    );
    for (id, policy) in [(2, "none"), (3, "manifest")] {
        let response = send_rpc(
            &mut writer,
            &mut reader,
            &json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "name":"pleb_extract","arguments":{
                    "content":html,"url":"https://example.org/guide",
                    "content_type":"text/html","max_bytes":2000,"resources":policy
                }
            }}),
        )
        .await;
        assert_eq!(response["result"]["isError"], false, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let (header, body) = text.split_once("\n\n").unwrap();
        assert!(body.len() <= 2000 && !body.contains("## Architecture"));
        assert!(header.contains("Architecture ("), "{header}");
        assert!(header.contains("| Examples ("), "{header}");
        assert!(header.contains("sections=[\"<heading>\"]"), "{header}");

        assert!(
            header.contains("UI-Gated: 1 tab in DOM (pass reveal=\"tabs\")"),
            "{header}"
        );
        assert!(!header.contains("--"));
        if policy == "manifest" {
            assert!(!header.contains("Resources:"));
        } else {
            let resources = header
                .lines()
                .find(|line| line.starts_with("Resources:"))
                .unwrap();
            assert!(resources.contains("resources=\"manifest\""), "{resources}");
            assert!(!resources.contains("stage_resources"), "{resources}");
        }
    }

    drop(writer);
    server_task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_single_fetch_defaults_to_document_byte_budget() {
    let base = spawn_mcp_test_origin().await;
    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(state_dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(serve_io(ctx, BufReader::new(server_in), server_out));
    let mut writer = client_out;
    let mut reader = BufReader::new(client_in);

    for (id, arguments, max_len, min_len) in [
        (
            1,
            json!({ "url": format!("{base}/large"), "render": "cronet" }),
            pleb::mcp::DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES,
            16 * 1024,
        ),
        (
            2,
            json!({ "url": format!("{base}/large"), "render": "cronet", "max_bytes": 10_000_000 }),
            pleb::mcp::MAX_MCP_DOCUMENT_OUTPUT_BYTES,
            pleb::mcp::DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES + 1,
        ),
    ] {
        let resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "pleb_fetch", "arguments": arguments }
            }),
        )
        .await;
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let (header, body) = text.split_once("\n\n").unwrap();
        assert!(
            body.len() <= max_len && body.len() >= min_len,
            "id={id} body={} expected in [{min_len}, {max_len}]",
            body.len()
        );
        assert!(header.contains("Next-Offset: "), "id={id} header={header}");
    }

    drop(writer);
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn setup_registers_and_removes_claude_and_codex_via_mock_clis() {
    use std::os::unix::fs::PermissionsExt;

    let work = TempStateDir::new();
    let fake_home = work.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let log_file = work.path().join("invocations.log");

    let write_mock = |name: &str| {
        let path = work.path().join(format!("mock-{name}.sh"));
        let script = format!(
            "#!/bin/sh\necho \"{name}:$*\" >> \"{}\"\nexit 0\n",
            log_file.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let mock_claude = write_mock("claude");
    let mock_codex = write_mock("codex");
    let fake_pleb_bin = "/fake/bin/pleb";
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. --dry-run does not invoke mock CLIs or write skill files.
    let dry_out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env_remove("CODEX_HOME")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env_remove("PLEB_CODEX_CONFIG")
        .env("PLEB_CODEX_BIN", &mock_codex)
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--dry-run"])
        .output()
        .await
        .unwrap();
    assert!(dry_out.status.success());
    assert!(!log_file.exists(), "dry-run must not run harness CLIs");
    assert!(!fake_home.join(".claude/skills/pleb/SKILL.md").exists());
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert!(dry_json["search_onboarding"]["state"].is_string());
    assert_eq!(dry_json["results"][0]["status"], "planned");
    assert_eq!(
        dry_json["results"][0]["command"],
        "claude mcp add -s user -t stdio pleb -- /fake/bin/pleb mcp"
    );
    assert_eq!(
        dry_json["results"][1]["command"],
        "codex mcp add pleb -- /fake/bin/pleb mcp"
    );

    // 2. Full `pleb setup --json` registers both harnesses and installs bundled skills.
    let reg_out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env_remove("CODEX_HOME")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env_remove("PLEB_CODEX_CONFIG")
        .env("PLEB_CODEX_BIN", &mock_codex)
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup"])
        .output()
        .await
        .unwrap();
    assert!(
        reg_out.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&reg_out.stderr)
    );
    let reg_json: Value = serde_json::from_slice(&reg_out.stdout).unwrap();
    assert_eq!(reg_json["results"][0]["status"], "configured");
    assert_eq!(reg_json["results"][1]["status"], "configured");
    assert!(fake_home.join(".claude/skills/pleb/SKILL.md").exists());
    assert!(fake_home.join(".codex/skills/pleb/SKILL.md").exists());

    let log_text = std::fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = log_text.lines().collect();
    assert_eq!(
        lines,
        vec![
            "claude:mcp add -s user -t stdio pleb -- /fake/bin/pleb mcp",
            "codex:mcp add pleb -- /fake/bin/pleb mcp",
        ]
    );

    // 3. Targeted `--target claude --scope local --skip-skill` touches only Claude.
    std::fs::remove_file(&log_file).unwrap();
    let claude_only = Command::new(pleb_bin)
        .current_dir(&fake_home)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env_remove("CODEX_HOME")
        .env_remove("PLEB_CODEX_CONFIG")
        .env("PLEB_CODEX_BIN", &mock_codex)
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--scope",
            "local",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(claude_only.status.success());
    let claude_log = std::fs::read_to_string(&log_file).unwrap();
    assert_eq!(
        claude_log.lines().collect::<Vec<_>>(),
        vec!["claude:mcp add -s local -t stdio pleb -- /fake/bin/pleb mcp"]
    );

    // 3b. Rollback-safe replacement: existing conflict runs add -> remove -> add;
    // unrelated add failure leaves existing registration untouched (zero remove calls).
    let conflict_log = work.path().join("conflict.log");
    let conflict_marker = work.path().join("already-registered.flag");
    std::fs::write(&conflict_marker, "1").unwrap();
    let conflict_claude = work.path().join("mock-claude-conflict.sh");
    std::fs::write(
        &conflict_claude,
        format!(
            "#!/bin/sh\necho \"claude:$*\" >> \"{}\"\nif [ \"$2\" = \"add\" ] && [ -f \"{}\" ]; then\n  echo \"MCP server pleb already exists in user config\" >&2\n  exit 1\nfi\nif [ \"$2\" = \"remove\" ]; then\n  rm -f \"{}\"\nfi\nexit 0\n",
            conflict_log.display(),
            conflict_marker.display(),
            conflict_marker.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&conflict_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let replace_out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &conflict_claude)
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--skip-skill",
            "--hooks",
            "none",
        ])
        .output()
        .await
        .unwrap();
    assert!(replace_out.status.success());
    assert_eq!(
        std::fs::read_to_string(&conflict_log)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec![
            "claude:mcp add -s user -t stdio pleb -- /fake/bin/pleb mcp",
            "claude:mcp remove -s user pleb",
            "claude:mcp add -s user -t stdio pleb -- /fake/bin/pleb mcp",
        ]
    );

    let fail_log = work.path().join("fail.log");
    let failing_claude = work.path().join("mock-claude-fail.sh");
    std::fs::write(
        &failing_claude,
        format!(
            "#!/bin/sh\necho \"claude:$*\" >> \"{}\"\necho \"permission denied\" >&2\nexit 1\n",
            fail_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&failing_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fail_out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &failing_claude)
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--skip-skill",
            "--hooks",
            "none",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(1));
    assert_eq!(
        std::fs::read_to_string(&fail_log)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec!["claude:mcp add -s user -t stdio pleb -- /fake/bin/pleb mcp"],
        "unrelated add failure must NOT run destructive mcp remove"
    );

    // 4. `--remove` runs remove commands only.
    std::fs::remove_file(&log_file).unwrap();
    let remove_out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env_remove("CODEX_HOME")
        .env_remove("PLEB_CODEX_CONFIG")
        .env("PLEB_CODEX_BIN", &mock_codex)
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--remove"])
        .output()
        .await
        .unwrap();
    assert!(remove_out.status.success());
    let rem_json: Value = serde_json::from_slice(&remove_out.stdout).unwrap();
    assert_eq!(rem_json["remove"], true);
    assert_eq!(rem_json["results"][0]["status"], "removed");
    assert_eq!(rem_json["results"][1]["status"], "removed");
    let rem_log = std::fs::read_to_string(&log_file).unwrap();
    assert_eq!(
        rem_log.lines().collect::<Vec<_>>(),
        vec!["claude:mcp remove -s user pleb", "codex:mcp remove pleb"]
    );

    // 5. Missing CLI under `--target all` reports `not_found`; explicit `--target claude` fails.
    let missing_all = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", work.path().join("no-claude"))
        .env("PLEB_CODEX_BIN", work.path().join("no-codex"))
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--skip-skill"])
        .output()
        .await
        .unwrap();
    assert!(missing_all.status.success());
    let missing_json: Value = serde_json::from_slice(&missing_all.stdout).unwrap();
    assert_eq!(missing_json["results"][0]["status"], "not_found");
    assert_eq!(missing_json["results"][1]["status"], "not_found");

    let missing_explicit = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", work.path().join("no-claude"))
        .env("PLEB_SETUP_BINARY", fake_pleb_bin)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--target", "claude"])
        .output()
        .await
        .unwrap();
    assert_eq!(missing_explicit.status.code(), Some(1));
    let missing_err: Value = serde_json::from_slice(&missing_explicit.stderr).unwrap();
    assert_eq!(missing_err["kind"], "setup_error");
}

#[cfg(unix)]
#[tokio::test]
async fn setup_codex_waits_for_the_tool_catalog_at_startup() {
    use std::os::unix::fs::PermissionsExt;
    let work = TempStateDir::new();
    let codex_home = work.path().join("codex");
    std::fs::create_dir(&codex_home).unwrap();
    let mock_codex = work.path().join("mock-codex.sh");
    std::fs::write(
        &mock_codex,
        "#!/bin/sh\nprintf '[mcp_servers.pleb]\\ncommand = \"pleb\"\\n' > \"$CODEX_HOME/config.toml\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("HOME", work.path())
        .env("CODEX_HOME", &codex_home)
        .env("PLEB_HOME", &work)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CODEX_BIN", &mock_codex)
        .env_remove("PLEB_CODEX_CONFIG")
        .args(["--json", "setup", "--target", "codex", "--skip-skill"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"][0]["status"], "configured");
    assert_eq!(
        report["results"][0]["detail"],
        "startup_readiness=catalog, startup_timeout_sec=45"
    );
    assert_eq!(
        std::fs::read_to_string(codex_home.join("config.toml")).unwrap(),
        "[mcp_servers.pleb]\nstartup_readiness = \"catalog\"\nstartup_timeout_sec = 45\ncommand = \"pleb\"\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn setup_installs_codex_skill_under_codex_home() {
    for target in ["codex", "all"] {
        let work = TempStateDir::new();
        let home = work.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let codex_home = work.path().join("codex");
        let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("HOME", &home)
            .env("CODEX_HOME", &codex_home)
            .env("PLEB_HOME", &work)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_CLAUDE_BIN", "/usr/bin/true")
            .env("PLEB_CODEX_BIN", "/usr/bin/true")
            .args(["setup", "--target", target, "--hooks", "none"])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "setup --target {target}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(codex_home.join("skills/pleb/SKILL.md").is_file());
        assert!(!home.join(".codex/skills").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn setup_claude_webfetch_hooks_preserve_settings_switch_modes_and_run_protocol() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let work = TempStateDir::new();
    let fake_home = work.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let settings_path = work.path().join("claude/settings.json");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    let mock_claude = work.path().join("mock-claude.sh");
    std::fs::write(&mock_claude, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&mock_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // Seed existing settings and unrelated user hooks that must survive every transition.
    let initial_settings = json!({
        "theme": "dark",
        "hooks": {
            "PreToolUse": [
                {
                    "matcher": "Bash",
                    "hooks": [{ "type": "command", "command": "/usr/local/bin/audit-bash" }]
                }
            ],
            "PostToolUseFailure": [
                {
                    "matcher": "Read",
                    "hooks": [{ "type": "command", "command": "/usr/local/bin/on-read-fail" }]
                }
            ]
        }
    });
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&initial_settings).unwrap(),
    )
    .unwrap();

    // 1. Install default redirect hook (PreToolUse) when --hooks is omitted.
    let redir = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &settings_path)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--target", "claude", "--skip-skill"])
        .output()
        .await
        .unwrap();
    assert!(
        redir.status.success(),
        "{}",
        String::from_utf8_lossy(&redir.stderr)
    );
    let redir_json: Value = serde_json::from_slice(&redir.stdout).unwrap();
    assert_eq!(redir_json["hook"]["status"], "configured");
    assert_eq!(redir_json["hook"]["mode"], "redirect");
    assert!(redir_json["hook"]["effect"]
        .as_str()
        .unwrap()
        .contains("redirected to pleb"));
    assert!(redir_json["hook"]["undo"]
        .as_str()
        .unwrap()
        .contains("--hooks fallback"));

    let after_redir: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(after_redir["theme"], "dark");
    assert_eq!(
        after_redir["hooks"]["PostToolUseFailure"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let pre_entries = after_redir["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre_entries.len(), 3);
    assert_eq!(
        pre_entries[1]["hooks"][0]["command"],
        "/fake/bin/pleb hook claude-webfetch --mode redirect"
    );
    assert_eq!(pre_entries[2]["matcher"], "WebSearch");
    assert_eq!(
        pre_entries[2]["hooks"][0]["command"],
        "/fake/bin/pleb hook claude-websearch --mode redirect"
    );

    // 1b. Human-readable setup output explains --hooks redirect effect and exact undo commands.
    let plain_plan = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &settings_path)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "setup",
            "--target",
            "claude",
            "--hooks",
            "redirect",
            "--dry-run",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(plain_plan.status.success());
    let plain_stdout = String::from_utf8_lossy(&plain_plan.stdout);
    assert!(
        plain_stdout.contains("PreToolUse redirects Claude Code WebFetch")
            && plain_stdout.contains("--hooks fallback")
            && plain_stdout.contains("--hooks redirect --remove"),
        "expected plain-English redirect summary and undo commands, got:\n{plain_stdout}"
    );

    // 2. Repeating the same hook install is idempotent (`up_to_date`).
    let redir_again = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &settings_path)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--hooks",
            "redirect",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(redir_again.status.success());
    let redir_again_json: Value = serde_json::from_slice(&redir_again.stdout).unwrap();
    assert_eq!(redir_again_json["hook"]["status"], "up_to_date");

    // 3. Switching to `--hooks fallback` removes PreToolUse pleb entry and installs PostToolUseFailure.
    let fb = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &settings_path)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--hooks",
            "fallback",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(fb.status.success());
    let fb_json: Value = serde_json::from_slice(&fb.stdout).unwrap();
    assert_eq!(fb_json["hook"]["status"], "configured");
    assert_eq!(fb_json["hook"]["mode"], "fallback");
    assert!(fb_json["hook"]["undo"]
        .as_str()
        .unwrap()
        .contains("--remove"));

    let after_fb: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(after_fb["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    let post_entries = after_fb["hooks"]["PostToolUseFailure"].as_array().unwrap();
    assert_eq!(post_entries.len(), 3);
    assert_eq!(
        post_entries[1]["hooks"][0]["command"],
        "/fake/bin/pleb hook claude-webfetch --mode fallback"
    );
    assert_eq!(post_entries[2]["matcher"], "WebSearch");
    assert_eq!(
        post_entries[2]["hooks"][0]["command"],
        "/fake/bin/pleb hook claude-websearch --mode fallback"
    );

    // 4. `--remove` strips only pleb's hook and leaves unrelated settings/hooks intact.
    let removed = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &settings_path)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--target", "claude", "--remove"])
        .output()
        .await
        .unwrap();
    assert!(removed.status.success());
    let rem_json: Value = serde_json::from_slice(&removed.stdout).unwrap();
    assert_eq!(rem_json["hook"]["status"], "removed");
    assert!(rem_json["hook"].get("effect").is_none());
    let after_rem: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(after_rem, initial_settings);

    // 5. Runtime hook adapter: fallback returns exit 0 JSON additionalContext; redirect exits 2 on stderr.
    let mut fb_child = Command::new(pleb_bin)
        .args(["hook", "claude-webfetch", "--mode", "fallback"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    fb_child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"tool_name":"WebFetch","tool_input":{"url":"https://docs.example.com/a"},"error":"HTTP 403"}"#)
        .await
        .unwrap();
    let fb_hook_out = fb_child.wait_with_output().await.unwrap();
    assert_eq!(fb_hook_out.status.code(), Some(0));
    let fb_hook_json: Value = serde_json::from_slice(&fb_hook_out.stdout).unwrap();
    assert_eq!(
        fb_hook_json["hookSpecificOutput"]["hookEventName"],
        "PostToolUseFailure"
    );
    let ctx = fb_hook_json["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("pleb_fetch"));
    assert!(ctx.contains("https://docs.example.com/a"));

    let mut redir_child = Command::new(pleb_bin)
        .args(["hook", "claude-webfetch", "--mode", "redirect"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    redir_child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"tool_name":"WebFetch","tool_input":{"url":"https://docs.example.com/b"}}"#)
        .await
        .unwrap();
    let redir_hook_out = redir_child.wait_with_output().await.unwrap();
    assert_eq!(redir_hook_out.status.code(), Some(2));
    assert!(redir_hook_out.stdout.is_empty());
    let redir_err = String::from_utf8_lossy(&redir_hook_out.stderr);
    assert!(redir_err.contains("pleb_fetch"));
    assert!(redir_err.contains("https://docs.example.com/b"));

    // 5b. WebSearch hook adapter forwards tool_input.query in both fallback and redirect modes.
    let mut ws_fb = Command::new(pleb_bin)
        .args(["hook", "claude-websearch", "--mode", "fallback"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ws_fb
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"tool_name":"WebSearch","tool_input":{"query":"tokio select cancel safety"}}"#,
        )
        .await
        .unwrap();
    let ws_fb_out = ws_fb.wait_with_output().await.unwrap();
    assert_eq!(ws_fb_out.status.code(), Some(0));
    let ws_fb_json: Value = serde_json::from_slice(&ws_fb_out.stdout).unwrap();
    let ws_ctx = ws_fb_json["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ws_ctx.contains("pleb_search") && ws_ctx.contains("tokio select cancel safety"));

    let mut ws_redir = Command::new(pleb_bin)
        .args(["hook", "claude-websearch", "--mode", "redirect"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ws_redir
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"tool_name":"WebSearch","tool_input":{"query":"rust async trait"}}"#)
        .await
        .unwrap();
    let ws_redir_out = ws_redir.wait_with_output().await.unwrap();
    assert_eq!(ws_redir_out.status.code(), Some(2));
    assert!(ws_redir_out.stdout.is_empty());
    let ws_redir_err = String::from_utf8_lossy(&ws_redir_out.stderr);
    assert!(ws_redir_err.contains("pleb_search") && ws_redir_err.contains("rust async trait"));

    // 6. CLI `pleb auth init-web-bot-auth --json` emits public directory JSON without private key d.
    let wba_out = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_WEB_BOT_AUTH_JWK")
        .env_remove("PLEB_WEB_BOT_AUTH_AGENT")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "auth",
            "init-web-bot-auth",
            "--agent",
            "https://bot.example.com",
            "--storage",
            "file",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        wba_out.status.success(),
        "{}",
        String::from_utf8_lossy(&wba_out.stderr)
    );
    let wba_json: Value = serde_json::from_slice(&wba_out.stdout).unwrap();
    assert_eq!(wba_json["agent_url"], "https://bot.example.com");
    assert_eq!(
        wba_json["directory_url"],
        "https://bot.example.com/.well-known/http-message-signatures-directory"
    );
    assert!(wba_json["public_jwk"]["d"].is_null());
    assert!(!String::from_utf8_lossy(&wba_out.stdout).contains("\"d\""));

    // 7. Bare `--hooks --dry-run` plans redirect hook without creating settings.json.
    let dry_settings_path = work.path().join("nonexistent-claude/settings.json");
    let dry_hooks = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &dry_settings_path)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--hooks",
            "--dry-run",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        dry_hooks.status.success(),
        "{}",
        String::from_utf8_lossy(&dry_hooks.stderr)
    );
    assert!(
        !dry_settings_path.exists(),
        "--dry-run must not create Claude settings.json"
    );
    let dry_hooks_json: Value = serde_json::from_slice(&dry_hooks.stdout).unwrap();
    assert_eq!(dry_hooks_json["hook"]["status"], "planned");
    assert_eq!(dry_hooks_json["hook"]["mode"], "redirect");
}

#[tokio::test]
async fn mcp_fetch_supports_section_offset_and_flag_parity() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    tokio::spawn(async move {
        let html = concat!(
            "<!doctype html><html><head><title>MCP Parity</title></head><body><main>",
            "<h1>MCP Parity</h1>",
            "<h2>Intro</h2><p>Opening notes for MCP parity verification.</p>",
            "<h2>Examples</h2>",
            "<p>See the <a href=\"/ref\">reference guide</a> and <img src=\"/fig.png\" alt=\"Fig\"> diagram.</p>",
            "<pre><code class=\"language-rust\">fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\n</code></pre>",
            "<form toolname=\"search_docs\" tooldescription=\"Search local docs\" action=\"/search\">",
            "<input type=\"text\" name=\"q\" required></form>",
            "<h2>Outro</h2><p>Closing notes here.</p>",
            "</main></body></html>"
        );
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    html.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(html.as_bytes()).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(state_dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );

    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);
    let ctx_server = Arc::clone(&ctx);
    let server_task = tokio::spawn(async move {
        serve_io(ctx_server, BufReader::new(server_in), server_out)
            .await
            .unwrap();
    });

    let mut writer = client_out;
    let mut reader = BufReader::new(client_in);

    let _ = send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(1, "2025-03-26"),
    )
    .await;

    // 1. Parameter conflict checks return JSON-RPC -32602.
    for (idx, bad_args) in [
        json!({ "url": format!("{base}/"), "sections": ["Examples"], "focus": "q" }),
        json!({ "url": format!("{base}/"), "offset": 10, "focus": "q" }),
        json!({ "url": format!("{base}/"), "sections": ["Examples"], "format": "html" }),
    ]
    .into_iter()
    .enumerate()
    {
        let err = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": "tools/call",
                "params": { "name": "pleb_fetch", "arguments": bad_args }
            }),
        )
        .await;
        assert_eq!(err["error"]["code"], -32602, "expected -32602: {err:?}");
    }

    // 2. sections + no_images + no_links + source literal + default Tools cue.
    let sec_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/"),
                    "render": "cronet",
                    "sections": ["Examples"],
                    "no_images": true,
                    "no_links": true,
                    "source": "literal"
                }
            }
        }),
    )
    .await;
    assert_eq!(sec_resp["result"]["isError"], false);
    let sec_text = sec_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(sec_text.contains("## Examples"), "text={sec_text}");
    assert!(sec_text.contains("Bytes:"), "text={sec_text}");
    assert!(!sec_text.contains("Opening notes for MCP parity verification."));
    assert!(!sec_text.contains("Closing notes here."));
    assert!(!sec_text.contains("/fig.png"));
    assert!(!sec_text.contains("](/ref"));

    // 3. metadata_only omits document body while preserving status/bytes headers.
    let meta_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/"),
                    "render": "cronet",
                    "metadata_only": true
                }
            }
        }),
    )
    .await;
    let meta_text = meta_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(meta_text.contains("Title: MCP Parity"), "text={meta_text}");
    assert!(meta_text.contains("Bytes:"), "text={meta_text}");
    assert!(!meta_text.contains("Opening notes for MCP parity verification."));

    // 5. offset continuation using Next-Offset header recovers the entire page.
    let mut offset = 0usize;
    let mut all_pages = String::new();
    for step in 0..10 {
        let mut args = json!({
            "url": format!("{base}/"),
            "render": "cronet",
            "max_bytes": 140
        });
        if offset > 0 {
            args["offset"] = json!(offset);
        }
        let page = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 200 + step,
                "method": "tools/call",
                "params": { "name": "pleb_fetch", "arguments": args }
            }),
        )
        .await;
        let text = page["result"]["content"][0]["text"].as_str().unwrap();
        all_pages.push_str(text);
        all_pages.push('\n');
        let next_line = text.lines().find(|l| l.starts_with("Next-Offset: "));
        match next_line {
            Some(line) => {
                let next_val: usize = line
                    .trim_start_matches("Next-Offset: ")
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(next_val > offset);
                offset = next_val;
            }
            None => break,
        }
    }
    assert!(all_pages.contains("fn one()"));
    assert!(all_pages.contains("fn four()"));
    assert!(all_pages.contains("Closing notes here."));

    drop(writer);
    server_task.await.unwrap();
}

#[tokio::test]
async fn mcp_fetch_supports_reveal_no_navigate_optional_url_and_ui_gated_headers() {
    use pleb::transport::cdp::ws::{accept_server, WsMessage as Message};

    let html = concat!(
        "<!doctype html><html><head><title>MCP Attach</title></head><body><main>",
        "<h1>MCP Attach</h1><p>Active visible content.</p>",
        "<div role=\"tablist\">",
        "<button role=\"tab\" aria-controls=\"m-js\" aria-selected=\"true\">JS</button>",
        "<button role=\"tab\" aria-controls=\"m-rs\" aria-selected=\"false\">Rust</button>",
        "</div>",
        "<div id=\"m-js\" role=\"tabpanel\"><p>npm install sdk</p></div>",
        "<div id=\"m-rs\" role=\"tabpanel\" hidden><p>cargo add sdk</p>",
        "<span style=\"opacity:0\">LEAK_MCP_HIDDEN</span></div>",
        "</main></body></html>"
    )
    .to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_port = listener.local_addr().unwrap().port();
    let html_bg = html.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let html = html_bg.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server(stream).await else {
                    return;
                };
                while let Ok(Some(msg)) = ws.recv().await {
                    let Message::Text(txt) = msg else {
                        if matches!(msg, Message::Close) {
                            let _ = ws.send(Message::Close).await;
                            break;
                        }
                        continue;
                    };
                    let val: Value = serde_json::from_str(&txt).unwrap();
                    let id = val["id"].as_i64().unwrap();
                    let method = val["method"].as_str().unwrap_or("");
                    let result = match method {
                        "Page.enable" | "DOM.enable" => json!({}),
                        "Page.getFrameTree" => json!({
                            "frameTree": {
                                "frame": {
                                    "id": "mf-mcp",
                                    "loaderId": "ldr-mcp",
                                    "url": "https://portal.example.com/app",
                                    "securityOrigin": "https://portal.example.com",
                                    "mimeType": "text/html"
                                }
                            }
                        }),
                        "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                        "DOM.getOuterHTML" => json!({ "outerHTML": html }),
                        _ => {
                            let err = json!({
                                "id": id,
                                "error": { "code": -32601, "message": "Method not found" }
                            });
                            let _ = ws.send(Message::Text(err.to_string())).await;
                            continue;
                        }
                    };
                    let reply = json!({ "id": id, "result": result });
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            cdp_url: Some(format!("ws://127.0.0.1:{ws_port}/devtools/page/mcp-1")),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(state_dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );

    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);
    let ctx_server = Arc::clone(&ctx);
    let server_task = tokio::spawn(async move {
        serve_io(ctx_server, BufReader::new(server_in), server_out)
            .await
            .unwrap();
    });
    let mut writer = client_out;
    let mut reader = BufReader::new(client_in);

    let _ = send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(1, "2025-03-26"),
    )
    .await;

    // 1. tools/list schema checks (`reveal`, `no_navigate`, optional `url`).
    let list_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let fetch_schema = &list_resp["result"]["tools"][0]["inputSchema"];
    assert_eq!(
        fetch_schema["properties"]["reveal"]["enum"],
        json!(["auto", "none", "tabs", "disclosures", "all"])
    );
    assert_eq!(fetch_schema["properties"]["no_navigate"]["type"], "boolean");
    assert!(
        fetch_schema
            .get("required")
            .is_none_or(|required| !required.as_array().unwrap().contains(&json!("url"))),
        "url should be optional in pleb_fetch schema, got {fetch_schema}"
    );

    // 2. Rejections returning JSON-RPC -32602.
    for (idx, bad_args) in [
        json!({ "url": "" }),
        json!({ "url": "", "no_navigate": true, "render": "cdp" }),
        json!({ "no_navigate": true, "render": "cronet" }),
        json!({ "no_navigate": true, "render": "cdp", "resources": "transcripts" }),
    ]
    .into_iter()
    .enumerate()
    {
        let err = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 300 + idx,
                "method": "tools/call",
                "params": { "name": "pleb_fetch", "arguments": bad_args }
            }),
        )
        .await;
        assert_eq!(err["error"]["code"], -32602, "expected -32602: {err:?}");
    }

    // 3. Also reject non-page browser CDP URL when no_navigate is true.
    let bad_cdp_dir = TempStateDir::new();
    let bad_ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: bad_cdp_dir.path().to_path_buf(),
            cdp_url: Some(format!("ws://127.0.0.1:{ws_port}/devtools/browser")),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(bad_cdp_dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );
    {
        let (c_out, s_in) = tokio::io::duplex(16 * 1024);
        let (s_out, c_in) = tokio::io::duplex(16 * 1024);
        let t = tokio::spawn(async move {
            serve_io(bad_ctx, BufReader::new(s_in), s_out)
                .await
                .unwrap();
        });
        let mut bw = c_out;
        let mut br = BufReader::new(c_in);
        let _ = send_rpc(&mut bw, &mut br, &initialize_request(1, "2025-03-26")).await;
        let browser_err = send_rpc(
            &mut bw,
            &mut br,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "pleb_fetch",
                    "arguments": { "no_navigate": true, "render": "cdp" }
                }
            }),
        )
        .await;
        assert_eq!(browser_err["error"]["code"], -32602, "got {browser_err:?}");
        drop(bw);
        t.await.unwrap();
    }

    // 4. Successful passive no_navigate attach (no url) emits UI-Gated header.
    let attach_none = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "no_navigate": true, "render": "cdp" }
            }
        }),
    )
    .await;
    assert_eq!(attach_none["result"]["isError"], false);
    let attach_text = attach_none["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        attach_text
            .contains("UI-Gated: 1 tab in DOM (pass reveal=\"tabs\") | untrusted labels: \"Rust\""),
        "text={attach_text}"
    );
    assert!(attach_text.contains("npm install sdk"));
    assert!(!attach_text.contains("cargo add sdk"));
    assert!(!attach_text.contains("LEAK_MCP_HIDDEN"));

    // 5. reveal="tabs" recovers hidden Rust tabpanel while suppressing concealed LEAK_MCP_HIDDEN.
    let attach_tabs = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "no_navigate": true, "render": "cdp", "reveal": "tabs" }
            }
        }),
    )
    .await;
    let tabs_text = attach_tabs["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(tabs_text.contains("## Tab: Rust"), "tabs={tabs_text}");
    assert!(tabs_text.contains("cargo add sdk"));
    assert!(!tabs_text.contains("LEAK_MCP_HIDDEN"));

    // 6. metadata_only=true retains UI-Gated header without leaking body or concealed text.
    let attach_meta = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "no_navigate": true, "render": "cdp", "metadata_only": true }
            }
        }),
    )
    .await;
    let meta_text = attach_meta["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        meta_text
            .contains("UI-Gated: 1 tab in DOM (pass reveal=\"tabs\") | untrusted labels: \"Rust\""),
        "meta={meta_text}"
    );
    assert!(!meta_text.contains("npm install sdk"));
    assert!(!meta_text.contains("cargo add sdk"));
    assert!(!meta_text.contains("LEAK_MCP_HIDDEN"));

    drop(writer);
    server_task.await.unwrap();
}

#[tokio::test]
async fn mcp_pleb_fetch_exposes_reveal_and_scroll_and_enforces_validation() {
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            cdp_url: Some("ws://127.0.0.1:9222/devtools/page/abc".to_string()),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap(),
    );
    let (mut writer, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let _ = serve_io(ctx, BufReader::new(server_in), server_out).await;
    });
    let mut reader = BufReader::new(client_in);

    let list_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let fetch_tool = tools.iter().find(|t| t["name"] == "pleb_fetch").unwrap();
    let props = &fetch_tool["inputSchema"]["properties"];
    assert_eq!(
        props["reveal"]["enum"],
        json!(["auto", "none", "tabs", "disclosures", "all"])
    );
    assert_eq!(props["scroll"]["minimum"], json!(0));
    assert_eq!(props["scroll"]["maximum"], json!(20));

    for (id, bad_args, snippet) in [
        (
            2,
            json!({ "url": "https://example.com", "scroll": 21 }),
            "between 0 and 20",
        ),
        (
            4,
            json!({ "url": "https://example.com", "render": "cdp", "no_navigate": true, "scroll": 1 }),
            "no_navigate",
        ),
        (
            6,
            json!({ "url": "https://example.com", "render": "cronet", "scroll": 2 }),
            "browser renderer",
        ),
    ] {
        let resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "pleb_fetch", "arguments": bad_args }
            }),
        )
        .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "expected -32602 for {bad_args}, got {resp}"
        );
        let msg = resp["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains(snippet),
            "expected '{snippet}' in MCP error '{msg}'"
        );
    }

    drop(writer);
    server_task.await.unwrap();
}

#[tokio::test]
async fn mcp_exploration_rejects_private_and_userinfo_seeds_before_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state_dir = TempStateDir::new();
    for allow_local in [false, true] {
        let context = Arc::new(
            RuntimeContext::new(RuntimeConfig {
                state_dir: state_dir.path().to_path_buf(),
                use_daemon: false,
                allow_local_mcp_batch_for_tests: allow_local,
                no_web_bot_auth: true,
                ..Default::default()
            })
            .unwrap(),
        );
        let (mut client_out, server_in) = tokio::io::duplex(4096);
        let (server_out, client_in) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve_io(context, BufReader::new(server_in), server_out));
        let mut reader = BufReader::new(client_in);

        for tool in ["pleb_crawl", "pleb_map"] {
            let mut urls = vec![format!("http://user:password@{address}/docs")];
            if !allow_local {
                urls.push(format!("http://{address}/docs"));
            }
            for url in urls {
                let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":tool,"arguments":{"url":url}}});
                let response = send_rpc(&mut client_out, &mut reader, &request).await;
                assert_eq!(response["error"]["code"], -32602);
            }
        }
        drop(client_out);
        task.await.unwrap().unwrap();
    }
    let context = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        use_daemon: false,
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let err = pleb::crawl::map(
        &context,
        &format!("http://{address}/docs"),
        pleb::crawl::MapOptions {
            max_attempts: 0,
            respect_robots: false,
            public_only: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("local or private host"),
        "expected fail-closed public-only seed error, got: {err:#}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn mcp_structured_negotiation_is_session_scoped() {
    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            use_daemon: false,
            cef_renderer_executable: Some(state_dir.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );

    for (requested, expected) in [
        (Some("2025-11-25"), Some("2025-11-25")),
        (Some("2025-06-18"), Some("2025-06-18")),
        (None, None),
        (Some("2025-03-26"), Some("2025-03-26")),
        (Some("2024-11-05"), Some("2024-11-05")),
        (Some("unsupported"), Some("2025-11-25")),
    ] {
        let (mut writer, server_in) = tokio::io::duplex(4096);
        let (server_out, client_in) = tokio::io::duplex(4096);
        let server = tokio::spawn(serve_io(ctx.clone(), BufReader::new(server_in), server_out));
        let mut reader = BufReader::new(client_in);
        if let Some(requested) = requested {
            let response =
                send_rpc(&mut writer, &mut reader, &initialize_request(1, requested)).await;
            assert_eq!(response["result"]["protocolVersion"], expected.unwrap());
        }
        for (name, arguments, error) in [
            (
                "pleb_extract",
                json!({"content_type": "text/markdown", "content": "# Manual"}),
                false,
            ),
            (
                "pleb_extract",
                json!({"content_type": "image/png", "content": "\0"}),
                true,
            ),
            ("pleb_status", json!({}), false),
        ] {
            let response = send_rpc(
                &mut writer,
                &mut reader,
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }),
            )
            .await;
            let result = &response["result"];
            assert_eq!(result["isError"], error, "{response}");
            let current = matches!(expected, Some("2025-11-25" | "2025-06-18"));
            let has_page = name == "pleb_extract" && !error;
            let structured = result.get("structuredContent");
            assert_eq!(structured.is_some(), current && !has_page, "{response}");
            if current {
                let (metadata, text) = if has_page {
                    (page_meta(result), page_text(result))
                } else {
                    let text = result["content"][0]["text"].as_str().unwrap();
                    (structured.unwrap().clone(), text)
                };
                if error {
                    assert!(metadata["hint"].is_string() && metadata.get("exit_code").is_none());
                } else if name == "pleb_status" {
                    assert_eq!(text.lines().count(), 1);
                    assert_eq!(metadata["daemon"]["running"], false);
                    assert!(text.ends_with("| Daemon: stopped"), "{text}");
                    assert!(metadata["cronet_enabled"].is_boolean());
                } else {
                    assert_eq!(text, "# Manual");
                    assert!(metadata.get("content_bytes").is_none());
                    assert!(metadata.get("timing_ms").is_none());
                    assert!(metadata.get("content").is_none());
                    assert_eq!(metadata["acquired_sha256"].as_str().map(str::len), Some(64));
                }
            }
        }
        drop(writer);
        server.await.unwrap().unwrap();
    }
}

struct EvidenceSession {
    writer: tokio::io::DuplexStream,
    reader: BufReader<tokio::io::DuplexStream>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl EvidenceSession {
    fn context(state: &TempStateDir, allow_local: bool) -> Arc<RuntimeContext> {
        Arc::new(
            RuntimeContext::new(RuntimeConfig {
                state_dir: state.path().to_path_buf(),
                timeout: Duration::from_secs(5),
                use_daemon: false,
                no_web_bot_auth: true,
                allow_local_mcp_batch_for_tests: allow_local,
                cef_renderer_executable: Some(state.path().join("missing-cef")),
                ..Default::default()
            })
            .unwrap(),
        )
    }

    async fn start(context: Arc<RuntimeContext>, protocol: &str) -> Self {
        let (mut writer, server_in) = tokio::io::duplex(4096);
        let (server_out, client_in) = tokio::io::duplex(4096);
        let server = tokio::spawn(serve_io(context, BufReader::new(server_in), server_out));
        let mut reader = BufReader::new(client_in);
        let response = send_rpc(&mut writer, &mut reader, &initialize_request(1, protocol)).await;
        assert_eq!(response["result"]["protocolVersion"], protocol);
        Self {
            writer,
            reader,
            server,
        }
    }

    async fn call(&mut self, arguments: Value) -> Value {
        let response = send_rpc(
            &mut self.writer,
            &mut self.reader,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "pleb_evidence", "arguments": arguments}}),
        )
        .await;
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }

    async fn output(&mut self, arguments: Value) -> Value {
        let result = self.call(arguments).await;
        assert_eq!(result["isError"], false, "{result}");
        result
    }

    async fn error(&mut self, arguments: Value, kind: &str, _exit_code: i32) -> Value {
        let result = self.call(arguments).await;
        assert_eq!(result["isError"], true, "{result}");
        let payload = result["structuredContent"].clone();
        assert_eq!(payload["kind"], kind, "{payload}");
        assert!(payload["hint"].is_string() && payload.get("exit_code").is_none());
        assert!(payload["error"].is_string());
        assert!(payload.as_object().unwrap().keys().all(|key| [
            "error",
            "kind",
            "hint",
            "block_reason"
        ]
        .contains(&key.as_str())));
        payload
    }

    async fn close(self) {
        drop(self.writer);
        self.server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn evidence_mcp_enforces_collection_access_and_passage_pagination_offline() {
    use pleb::evidence::{ops, McpAccess};

    let state = TempStateDir::new();
    let input = state.path().join("manual.md");
    let mut manual = "# Manual\n\nCafé latency guide.\n".to_owned();
    for section in 1..=9 {
        use std::fmt::Write;
        write!(manual, "\n## Section {section}\n\nLatency notes.\n").unwrap();
    }
    std::fs::write(&input, manual).unwrap();
    let mut receipts = Vec::new();
    for (name, access) in [
        ("hidden", McpAccess::None),
        ("reader", McpAccess::ReadOnly),
        ("writer", McpAccess::ReadWrite),
    ] {
        let collection = name.parse().unwrap();
        ops::init_collection(state.path(), &collection, 1_000_000, 4, access).unwrap();
        receipts.push(
            ops::import_local_snapshot(
                state.path(),
                None,
                &collection,
                ops::ImportOptions {
                    source: ops::ImportSource::Path(input.clone()),
                    url: None,
                    content_type: None,
                    expected_sha256: None,
                    allow_mcp_exposure: true,
                    max_collection_bytes: None,
                },
            )
            .await
            .unwrap(),
        );
    }
    let [hidden, reader, writer] = receipts.as_slice() else {
        unreachable!()
    };
    let context = EvidenceSession::context(&state, false);
    let mut session = EvidenceSession::start(context.clone(), "2025-06-18").await;

    use std::os::fd::AsRawFd;
    let hidden_lock = std::fs::OpenOptions::new()
        .write(true)
        .open(state.path().join("evidence/.locks/hidden.lock"))
        .unwrap();
    // SAFETY: the open file owns the FD through the exclusive lock.
    assert_eq!(
        unsafe { libc::flock(hidden_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let hidden_manifest = state.path().join("evidence/hidden/manifest.json");
    std::fs::write(hidden_manifest, b"corrupt private manifest").unwrap();

    // Close the private lock from an OS thread if a regression blocks the RPC.
    let (release, closed) = std::sync::mpsc::channel();
    let lock_holder = std::thread::spawn(move || {
        let signaled = closed
            .recv_timeout(std::time::Duration::from_secs(3))
            .is_ok();
        drop(hidden_lock);
        signaled
    });
    let result = session.output(json!({"action": "list"})).await;
    let collections = result["structuredContent"]["collections"]
        .as_array()
        .unwrap();
    assert_eq!(
        collections
            .iter()
            .map(|summary| summary["collection"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["reader", "writer"]
    );
    release.send(()).unwrap();
    assert!(
        lock_holder.join().unwrap(),
        "MCP list waited for a private collection lock"
    );
    assert!(!result.to_string().contains("hidden"));

    let page=session.output(json!({"action":"outline","collection":"reader","snapshot_id":reader.snapshot_id,"offset":2,"limit":2})).await;
    assert_eq!(
        page["structuredContent"]["units"].as_array().unwrap().len(),
        2
    );
    assert_eq!(page["structuredContent"]["units"][0]["locator"], "sec:2");
    assert!(page["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("#sec:2"));
    let local_url = "http://127.0.0.1:1/public";
    for arguments in [
        json!({"action": "list", "collection": "hidden"}),
        json!({"action":"outline","collection":"hidden","snapshot_id":hidden.snapshot_id}),
        json!({"action": "read", "citation": hidden.citation}),
        json!({"action": "search", "collection": "hidden", "query": "latency"}),
        json!({"action": "diff", "left": hidden.citation, "right": reader.citation}),
        json!({"action": "diff", "left": reader.citation, "right": hidden.citation}),
        json!({"action": "diff", "collection": "hidden", "url": local_url}),
        json!({"action": "capture", "collection": "hidden", "url": local_url}),
        json!({"action": "delete", "collection": "hidden", "snapshot_id": hidden.snapshot_id}),
        json!({"action": "capture", "collection": "reader", "url": local_url}),
        json!({"action": "delete", "collection": "reader", "snapshot_id": reader.snapshot_id}),
    ] {
        session.error(arguments, "evidence_access_denied", 1).await;
    }

    let absent_citation = format!("cite:absent/{}#doc", hidden.snapshot_id);
    for (hidden_args, absent_args) in [
        (
            json!({"action": "list", "collection": "hidden"}),
            json!({"action": "list", "collection": "absent"}),
        ),
        (
            json!({"action": "read", "citation": hidden.citation}),
            json!({"action": "read", "citation": absent_citation}),
        ),
        (
            json!({"action": "search", "collection": "hidden", "query": "latency"}),
            json!({"action": "search", "collection": "absent", "query": "latency"}),
        ),
        (
            json!({"action": "diff", "left": hidden.citation, "right": reader.citation}),
            json!({"action": "diff", "left": absent_citation, "right": reader.citation}),
        ),
        (
            json!({"action": "diff", "left": reader.citation, "right": hidden.citation}),
            json!({"action": "diff", "left": reader.citation, "right": absent_citation}),
        ),
        (
            json!({"action": "delete", "collection": "hidden", "snapshot_id": hidden.snapshot_id}),
            json!({"action": "delete", "collection": "absent", "snapshot_id": hidden.snapshot_id}),
        ),
        (
            json!({"action": "capture", "collection": "hidden", "url": local_url}),
            json!({"action": "capture", "collection": "absent", "url": local_url}),
        ),
    ] {
        assert_eq!(
            session.call(hidden_args).await,
            session.call(absent_args).await
        );
    }
    assert!(!state.path().join("evidence/.locks/absent.lock").exists());

    assert_eq!(
        session
            .output(json!({"action": "list", "collection": []}))
            .await,
        session.output(json!({"action": "list"})).await
    );
    let defaulted_read = session
        .output(json!({
            "action": "read", "citation": reader.citation, "verify_blob": null, "offset": []
        }))
        .await;
    assert_eq!(
        page_meta(&defaulted_read)["integrity"].get("blob_verified"),
        Some(&Value::Null)
    );
    assert_eq!(page_meta(&defaulted_read)["offset"], 0);
    assert_eq!(
        defaulted_read,
        session
            .output(json!({"action": "read", "citation": reader.citation}))
            .await
    );
    let defaulted_search = session
        .output(json!({
            "action": "search", "collection": "reader", "query": "latency", "limit": null
        }))
        .await;
    let search = &defaulted_search["structuredContent"];
    assert!(search["total_matches"].as_u64().unwrap() > 8);
    assert_eq!(search["matches"].as_array().unwrap().len(), 8);

    assert_eq!(
        session
            .output(json!({"action": "list", "collection": "reader"}))
            .await["structuredContent"]["snapshot_count"],
        1
    );
    assert_eq!(
        session
            .output(json!({"action": "search", "collection": "reader", "query": "latency"}))
            .await["structuredContent"]["match_outcome"],
        "matched"
    );
    assert_eq!(
        session
            .output(json!({"action": "diff", "left": reader.citation, "right": writer.citation}))
            .await["structuredContent"]["passage_changed"],
        false
    );

    let read = ops::read_evidence_citation(
        state.path(),
        &reader.citation.parse().unwrap(),
        0,
        None,
        true,
    )
    .unwrap();
    let offset = read.content.find("Café").unwrap();
    let arguments = json!({"action": "read", "citation": reader.citation, "verify_blob": true, "offset": offset, "max_bytes": 5});
    let result = session.output(arguments.clone()).await;
    let metadata = page_meta(&result);
    let passage = page_text(&result);
    assert_eq!(passage, "Café");
    assert_eq!(result.to_string().matches("Café").count(), 1);
    assert!(metadata.get("content").is_none());
    assert_eq!(metadata["truncated"], true);
    assert_eq!(metadata["next_offset"], offset + passage.len());
    assert_eq!(metadata["returned_bytes"], passage.len());
    assert_eq!(metadata["integrity"]["blob_verified"], true);

    let mut legacy = EvidenceSession::start(context, "2024-11-05").await;
    let legacy_read = legacy.output(arguments).await;
    assert!(legacy_read.get("structuredContent").is_none());
    let legacy_text = legacy_read["content"][0]["text"].as_str().unwrap();
    let (header, legacy_passage) = legacy_text.split_once("\n\n").unwrap();
    assert_eq!(legacy_passage, passage);
    assert!(header.contains(&format!("Next offset: {}", offset + passage.len())));
    let legacy_list = legacy
        .output(json!({"action": "list", "collection": "reader"}))
        .await;
    assert!(legacy_list.get("structuredContent").is_none());
    let legacy_metadata: Value =
        serde_json::from_str(legacy_list["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(legacy_metadata["snapshots"][0]["citation"], reader.citation);
    legacy.close().await;
    session.close().await;
}

#[tokio::test]
async fn localhost_evidence_mcp_captures_diffs_and_deletes_read_write_snapshots() {
    use pleb::evidence::{ops, McpAccess};

    let state = TempStateDir::new();
    let origin = spawn_mcp_test_origin().await;
    let url = format!("{origin}/doc");
    for name in ["writer", "secondary"] {
        ops::init_collection(
            state.path(),
            &name.parse().unwrap(),
            1_000_000,
            4,
            McpAccess::ReadWrite,
        )
        .unwrap();
    }
    let mut session =
        EvidenceSession::start(EvidenceSession::context(&state, true), "2025-06-18").await;
    session.error(json!({"action": "capture", "collection": "writer", "url": url, "max_collection_bytes": 900_000}), "invalid_input", 1).await;
    session.error(json!({"action": "capture", "collection": "writer", "url": url, "expected_sha256": "0".repeat(64)}), "digest_mismatch", 1).await;
    session
        .error(
            json!({"action": "capture", "collection": "uncreated", "url": url}),
            "evidence_access_denied",
            1,
        )
        .await;
    assert!(!state.path().join("evidence/uncreated").exists());
    assert!(!state.path().join("evidence/.locks/uncreated.lock").exists());

    let capture = |collection| json!({"action": "capture", "collection": collection, "url": url});
    let first = session.output(capture("writer")).await;
    let second = session.output(capture("writer")).await;
    let secondary = session.output(capture("secondary")).await;
    let first = &first["structuredContent"];
    let second = &second["structuredContent"];
    let secondary = &secondary["structuredContent"];

    let output = session
        .output(json!({"action": "list", "collection": "secondary"}))
        .await;
    assert_eq!(output["structuredContent"]["mcp_access"], "read_write");
    assert_eq!(
        output["structuredContent"]["snapshots"][0]["snapshot_id"],
        secondary["snapshot_id"]
    );
    let result = session
        .output(json!({"action": "search", "collection": "writer", "query": "guide"}))
        .await;
    assert_eq!(result["structuredContent"]["match_outcome"], "matched");
    let result = session.output(json!({"action": "read", "citation": first["citation"], "verify_blob": true, "offset": 2, "max_bytes": 7})).await;
    assert_eq!(page_meta(&result)["integrity"]["blob_verified"], true);
    assert_eq!(page_meta(&result)["returned_bytes"], 7);

    let slice = |output: &Value| format!("{}@0..8", output["citation"].as_str().unwrap());
    let reference = |output: &Value| format!("writer/{}", output["snapshot_id"].as_str().unwrap());
    for (arguments, mode, details) in [
        (
            json!({"action": "diff", "left": slice(first), "right": slice(second)}),
            "stored",
            "left_slice_sha256",
        ),
        (
            json!({"action": "diff", "left": reference(first), "right": reference(second)}),
            "stored",
            "changed_units",
        ),
        (
            json!({"action": "diff", "collection": "writer", "url": url, "reextract": true}),
            "reextracted",
            "changed_units",
        ),
    ] {
        let result = session.output(arguments).await;
        let output = &result["structuredContent"];
        assert_eq!(output["comparison_mode"], mode);
        assert_eq!(output["passage_changed"], false);
        assert!(output.get(details).is_some());
    }
    for (collection, snapshot, remaining) in [("writer", first, 1), ("secondary", secondary, 0)] {
        let result = session.output(json!({"action": "delete", "collection": collection, "snapshot_id": snapshot["snapshot_id"]})).await;
        let output = &result["structuredContent"];
        assert_eq!(output["deleted_all"], false);
        assert_eq!(output["deleted_snapshot_id"], snapshot["snapshot_id"]);
        assert_eq!(output["remaining_snapshots"], remaining);
    }
    session.close().await;
}

#[tokio::test]
async fn mcp_public_only_blocks_local_single_fetch_and_passive_attach() {
    use pleb::context::{RuntimeConfig, RuntimeContext};
    use pleb::mcp::serve_io;
    use std::sync::Arc;
    use tokio::io::BufReader;

    let state = TempStateDir::new();

    // 1. CLI preflight rejects `--public-only` combined with `--proxy` with exit 6.
    let conflict = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "--json",
            "--state-dir",
            state.path().to_str().unwrap(),
            "mcp",
            "--public-only",
            "--proxy",
            "http://127.0.0.1:8080",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(conflict.status.code(), Some(6));
    let conflict_err: Value = serde_json::from_slice(&conflict.stderr).unwrap();
    assert_eq!(conflict_err["kind"], "invalid_input");

    // 2. Under `mcp_public_only: true`, single-URL `pleb_fetch` rejects loopback targets
    //    and passive loopback CDP `no_navigate` attachment.
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            mcp_public_only: true,
            cdp_url: Some("ws://127.0.0.1:9222/devtools/page/test".into()),
            ..RuntimeConfig::default()
        })
        .unwrap(),
    );
    let (mut writer, server_in) = tokio::io::duplex(8192);
    let (server_out, client_in) = tokio::io::duplex(8192);
    let server = tokio::spawn(serve_io(ctx, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_in);

    let init = send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(1, "2025-11-25"),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");

    let local_fetch = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "url": "http://127.0.0.1:9/private" }
            }
        }),
    )
    .await;
    assert_eq!(local_fetch["error"]["code"], -32602, "{local_fetch}");
    assert!(
        local_fetch["error"]["message"]
            .as_str()
            .unwrap()
            .contains("local or private host"),
        "{local_fetch}"
    );

    let passive_attach = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": { "render": "cdp", "no_navigate": true }
            }
        }),
    )
    .await;
    assert_eq!(passive_attach["error"]["code"], -32602, "{passive_attach}");
    assert!(
        passive_attach["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--public-only"),
        "{passive_attach}"
    );

    drop(writer);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn focus_recovery_hints_lead_to_executable_pinned_reads() {
    let url = format!("{}/large", spawn_mcp_test_origin().await);
    let state = TempStateDir::new();
    let mut session =
        EvidenceSession::start(EvidenceSession::context(&state, true), "2025-11-25").await;
    let fetch = |args: Value| {
        json!({"jsonrpc":"2.0", "id":2, "method":"tools/call",
        "params":{"name":"pleb_fetch","arguments":args}})
    };
    let miss = send_rpc(
        &mut session.writer,
        &mut session.reader,
        &fetch(json!({"url":url,"focus":"missing_symbol","max_bytes":512})),
    )
    .await;
    let metadata = page_meta(&miss["result"]);
    assert_eq!(metadata["focus_outcome"], "no_match", "{miss}");
    let warning = metadata["warning"].as_str().unwrap();
    assert!(warning.contains("remove --focus") && warning.contains("outline=true"));
    let offset = metadata["next_offset"].as_u64().unwrap();
    let digest = metadata["acquired_sha256"].as_str().unwrap();
    for (option, expected) in [
        (json!({"offset":offset}), "Paragraph"),
        (json!({"outline":true}), "[#1]"),
        (json!({"sections":["#1"]}), "Paragraph 0"),
    ] {
        let mut args = json!({"url":url,"expected_sha256":digest,"max_bytes":512});
        args.as_object_mut()
            .unwrap()
            .extend(option.as_object().unwrap().clone());
        let reply = send_rpc(&mut session.writer, &mut session.reader, &fetch(args)).await;
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{reply}");
        assert_eq!(page_meta(result)["acquired_sha256"], digest);
        assert!(page_text(result).contains(expected), "{result}");
        assert!(page_meta(result).get("focus_outcome").is_none());
    }
    session.close().await;
}

#[tokio::test]
async fn cli_focus_miss_can_resume_without_focus() {
    let url = format!("{}/large", spawn_mcp_test_origin().await);
    let state = TempStateDir::new();
    let fetch = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pleb"));
        command
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(state.path())
            .args(["fetch", "--no-daemon", "--json", "--max-bytes", "512", &url])
            .args(args);
        command
    };
    let miss = fetch(&["--focus", "missing_symbol"])
        .output()
        .await
        .unwrap();
    assert!(miss.status.success(), "{miss:?}");
    let meta: Value = serde_json::from_slice(&miss.stdout).unwrap();
    assert_eq!(meta["focus_outcome"], "no_match");
    assert!(meta["warning"].as_str().unwrap().contains("remove --focus"));
    let offset = meta["next_offset"].as_u64().unwrap().to_string();
    let next = fetch(&[
        "--offset",
        &offset,
        "--expect-sha256",
        meta["acquired_sha256"].as_str().unwrap(),
    ])
    .output()
    .await
    .unwrap();
    assert!(next.status.success(), "{next:?}");
    let resumed: Value = serde_json::from_slice(&next.stdout).unwrap();
    assert_ne!(resumed["content"], meta["content"]);
    assert!(resumed["content"].as_str().unwrap().contains("Paragraph"));
    assert!(resumed.get("focus_outcome").is_none());
}

#[tokio::test]
async fn mcp_core_profile_tool_scoping_and_find_budget_support() {
    let base = spawn_mcp_test_origin().await;
    let state = TempStateDir::new();
    let cfg = RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        no_web_bot_auth: true,
        mcp_profile: pleb::context::McpProfile::Core,
        cef_renderer_executable: Some(state.path().join("missing-cef")),
        ..Default::default()
    };
    let ctx = Arc::new(RuntimeContext::new(cfg).unwrap());

    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_in) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        serve_io(ctx, BufReader::new(server_in), server_out)
            .await
            .unwrap();
    });
    let mut writer = client_out;
    let mut reader = BufReader::new(client_in);

    let init = send_rpc(
        &mut writer,
        &mut reader,
        &initialize_request(1, "2025-11-25"),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");

    let list_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": u64::MAX, "method": "tools/list"}),
    )
    .await;
    assert_eq!(list_resp["id"], u64::MAX);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tool_names, vec!["pleb_fetch", "pleb_search", "pleb_status"]);
    for tool in tools {
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()),
            "core tool missing description: {tool}"
        );
        for (prop, schema) in tool["inputSchema"]["properties"].as_object().unwrap() {
            assert!(
                schema["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "core tool {} property '{prop}' missing description",
                tool["name"]
            );
        }
    }

    // Disallowed tools outside the core profile are rejected as unknown.
    for blocked_tool in ["pleb_crawl", "pleb_map", "pleb_extract", "pleb_evidence"] {
        let resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": blocked_tool, "arguments": {}}
            }),
        )
        .await;
        assert_eq!(resp["error"]["code"], -32602, "{blocked_tool}: {resp}");
        assert!(
            resp["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown tool"),
            "{blocked_tool}: {resp}"
        );
    }

    // Non-core arguments on pleb_fetch and pleb_search are rejected.
    let bad_fetch = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"url": format!("{base}/doc"), "render": "cronet"}
            }
        }),
    )
    .await;
    assert_eq!(bad_fetch["error"]["code"], -32602, "{bad_fetch}");
    let bad_search = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "pleb_search",
                "arguments": {"query": "rust", "provider": "brave"}
            }
        }),
    )
    .await;
    assert_eq!(bad_search["error"]["code"], -32602, "{bad_search}");

    // Core pleb_fetch supports whole-document find (match + certified absent).
    let found = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"url": format!("{base}/doc"), "find": "Clean markdown"}
            }
        }),
    )
    .await;
    assert_eq!(found["result"]["isError"], false, "{found}");
    let found_text = page_text(&found["result"]);
    assert!(found_text.contains("Clean markdown"), "{found_text}");
    assert!(!found_text.contains("Find:"), "{found_text}");
    assert_eq!(
        page_meta(&found["result"])["find_result"]["certified_absent"],
        false
    );
    assert_eq!(
        page_meta(&found["result"])["find_result"]["total_matches"],
        1
    );
    assert_eq!(
        page_meta(&found["result"])["find_result"]["matches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let absent = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"url": format!("{base}/doc"), "find": "never_appears_here"}
            }
        }),
    )
    .await;
    assert_eq!(absent["result"]["isError"], false, "{absent}");
    let absent_text = page_text(&absent["result"]);
    assert!(
        absent_text.contains("No matches for \"never_appears_here\" (certified absent across complete clean document)."),
        "{absent_text}"
    );
    assert_eq!(
        page_meta(&absent["result"])["find_result"]["certified_absent"],
        true
    );

    // Core pleb_fetch exposes `scope` and keeps OutsideScope advice aligned with core inputs.
    let outside_clean = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 141,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"url": format!("{base}/footer-doc"), "find": "footer-edition-2026"}
            }
        }),
    )
    .await;
    assert_eq!(outside_clean["result"]["isError"], false, "{outside_clean}");
    let outside_clean_text = page_text(&outside_clean["result"]);
    assert!(
        outside_clean_text.contains("Check the full scope."),
        "{outside_clean_text}"
    );
    assert!(
        !outside_clean_text.contains("raw page"),
        "{outside_clean_text}"
    );

    let full_hit = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 142,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/footer-doc"),
                    "scope": "full",
                    "find": "footer-edition-2026"
                }
            }
        }),
    )
    .await;
    assert_eq!(full_hit["result"]["isError"], false, "{full_hit}");
    assert_eq!(
        page_meta(&full_hit["result"])["find_result"]["total_matches"],
        1
    );
    assert!(
        page_text(&full_hit["result"]).contains("footer-edition-2026"),
        "{}",
        page_text(&full_hit["result"])
    );

    let outside_full = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 143,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": format!("{base}/footer-doc"),
                    "scope": "full",
                    "find": "meta-secret-token"
                }
            }
        }),
    )
    .await;
    assert_eq!(outside_full["result"]["isError"], false, "{outside_full}");
    let outside_full_text = page_text(&outside_full["result"]);
    assert!(
        outside_full_text.contains("outside rendered text"),
        "{outside_full_text}"
    );
    assert!(
        !outside_full_text.contains("Check the raw page"),
        "{outside_full_text}"
    );

    // Core pleb_search validates budget enum cleanly.
    let bad_budget = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "pleb_search",
                "arguments": {"query": "rust", "budget": "unlimited"}
            }
        }),
    )
    .await;
    assert_eq!(bad_budget["error"]["code"], -32602, "{bad_budget}");

    let status_resp = send_rpc(
        &mut writer,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {"name": "pleb_status", "arguments": {}}
        }),
    )
    .await;
    assert_eq!(status_resp["result"]["isError"], false, "{status_resp}");

    drop(writer);
    server.await.unwrap();

    // Also verify CLI flag `--profile core` and env `PLEB_MCP_PROFILE=core` wire up end-to-end.
    for (args, env_val) in [
        (vec!["mcp", "--profile", "core"], None),
        (vec!["mcp"], Some("core")),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env_remove("PLEB_MCP_PROFILE")
            .envs(env_val.map(|v| ("PLEB_MCP_PROFILE", v)))
            .arg("--state-dir")
            .arg(state.path())
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut out_reader = BufReader::new(stdout);
        let _ = send_rpc(
            &mut stdin,
            &mut out_reader,
            &initialize_request(1, "2025-11-25"),
        )
        .await;
        let list = send_rpc(
            &mut stdin,
            &mut out_reader,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["pleb_fetch", "pleb_search", "pleb_status"]);
        drop(stdin);
        let status = child.wait().await.unwrap();
        assert!(status.success(), "{args:?} env={env_val:?}");
    }
}

#[tokio::test]
async fn mcp_full_profile_find_on_fetch_and_extract_plus_search_budget_and_conflicts() {
    let base = spawn_mcp_test_origin().await;
    let state = TempStateDir::new();
    let mut session =
        EvidenceSession::start(EvidenceSession::context(&state, true), "2025-11-25").await;

    // 1. pleb_extract with find (match + certified_absent).
    let html = "<html><head><title>Spec</title></head><body><main><h1>Spec</h1><p>Alpha token appears in section one.</p></main></body></html>";
    let extract_hit = send_rpc(
        &mut session.writer,
        &mut session.reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {"content": html, "content_type": "text/html", "find": "Alpha token"}
            }
        }),
    )
    .await;
    assert_eq!(extract_hit["result"]["isError"], false, "{extract_hit}");
    let hit_text = page_text(&extract_hit["result"]);
    assert!(hit_text.contains("Alpha token"), "{extract_hit}");
    assert!(!hit_text.contains("Find:"), "{extract_hit}");
    assert_eq!(
        page_meta(&extract_hit["result"])["find_result"]["total_matches"],
        1
    );
    assert_eq!(
        page_meta(&extract_hit["result"])["find_result"]["matches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        page_meta(&extract_hit["result"])["find_result"]["certified_absent"],
        false
    );

    let extract_miss = send_rpc(
        &mut session.writer,
        &mut session.reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {"content": html, "content_type": "text/html", "find": "Omega token"}
            }
        }),
    )
    .await;
    assert_eq!(extract_miss["result"]["isError"], false, "{extract_miss}");
    assert!(
        page_text(&extract_miss["result"]).contains(
            "No matches for \"Omega token\" (certified absent across complete clean document)."
        ),
        "{extract_miss}"
    );
    assert_eq!(
        page_meta(&extract_miss["result"])["find_result"]["certified_absent"],
        true
    );

    // 2. A list gives each phrase its own outcome, in single reads and in batch items, where a
    //    bare string still works.
    let extract_several = send_rpc(
        &mut session.writer,
        &mut session.reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {"content": html, "content_type": "text/html", "find": ["Alpha token", "Omega token"]}
            }
        }),
    )
    .await;
    let several_terms = |first: &str, second: &str| {
        json!([
            {"query": first, "total_matches": 1, "certified_absent": false},
            {"query": second, "total_matches": 0, "certified_absent": true}
        ])
    };
    let several = &page_meta(&extract_several["result"])["find_result"];
    assert_eq!(
        several["terms"],
        several_terms("Alpha token", "Omega token")
    );
    assert_eq!(several["certified_absent"], false);

    let batch = send_rpc(
        &mut session.writer,
        &mut session.reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"requests": [
                    {"url": format!("{base}/doc"), "find": "never_appears_here"},
                    {"url": format!("{base}/doc"), "find": ["Clean markdown", "never_appears_here"]}
                ]}
            }
        }),
    )
    .await;
    let items = &page_meta(&batch["result"])["items"];
    assert_eq!(items[0]["find_result"]["certified_absent"], true, "{batch}");
    assert!(items[0]["find_result"].get("terms").is_none(), "{batch}");
    assert_eq!(
        items[1]["find_result"]["terms"],
        several_terms("Clean markdown", "never_appears_here"),
        "{batch}"
    );

    for (find, message) in [
        (json!(["Alpha", 7]), "find[1]"),
        (json!({"any": ["Alpha"]}), "a string or a list of strings"),
        (json!(" "), "find"),
        (json!(vec!["q"; 9]), "'find' accepts at most 8 phrases"),
    ] {
        let rejected = send_rpc(
            &mut session.writer,
            &mut session.reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 24,
                "method": "tools/call",
                "params": {"name": "pleb_extract", "arguments": {"content": html, "find": find}}
            }),
        )
        .await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
        assert!(rejected.to_string().contains(message), "{rejected}");
    }

    // 3. Projection conflicts with find are rejected on MCP tools.
    for bad_args in [
        json!({"url": format!("{base}/doc"), "find": "Clean", "focus": "Clean"}),
        json!({"url": format!("{base}/doc"), "find": "Clean", "outline": true}),
        json!({"url": format!("{base}/doc"), "find": "Clean", "sections": ["#1"]}),
        json!({"url": format!("{base}/doc"), "find": "Clean", "offset": 10}),
        json!({"url": format!("{base}/doc"), "find": "Clean", "metadata_only": true}),
        json!({"url": format!("{base}/doc"), "find": "Clean", "format": "html"}),
    ] {
        let resp = send_rpc(
            &mut session.writer,
            &mut session.reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": bad_args}
            }),
        )
        .await;
        assert_eq!(resp["error"]["code"], -32602, "{bad_args}: {resp}");
    }

    // 3. pleb_search rejects invalid budget values with -32602.
    let bad_budget = send_rpc(
        &mut session.writer,
        &mut session.reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": {"name": "pleb_search", "arguments": {"query": "rust", "budget": "invalid"}}
        }),
    )
    .await;
    assert_eq!(bad_budget["error"]["code"], -32602, "{bad_budget}");

    session.close().await;
}

/// Runs in a child process because the search address comes from the environment. Without one,
/// the search would go to the public DuckDuckGo site.
#[tokio::test]
async fn mcp_search_accepts_the_free_only_budget() {
    let origin = spawn_mcp_test_origin().await;
    let state = TempStateDir::new();
    let mut command = crate::pleb(state.path());
    for key in [
        "BRAVE_API_KEY",
        "TAVILY_API_KEY",
        "SERPER_API_KEY",
        "EXA_API_KEY",
        "FIRECRAWL_API_KEY",
        "PLEB_CREDENTIALS",
    ] {
        command.env_remove(key);
    }
    command
        .args(["mcp", "--no-daemon"])
        .env("SEARXNG_URL", &origin)
        // If that search ever fails, the DuckDuckGo fallback must not leave this machine.
        .env("PLEB_PROXY", "env")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = Command::from(command).kill_on_drop(true).spawn().unwrap();
    let search = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "pleb_search", "arguments": {"query": "rust", "budget": "free-only"}}
    });
    let mut stdin = child.stdin.take().unwrap();
    for request in [initialize_request(1, "2025-11-25"), search] {
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let response: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(response["result"]["isError"], false, "{response}");
    let found = response["result"].to_string();
    assert!(found.contains("https://example.com/rust-manual"), "{found}");
}

/// Claude Code and Codex show the model only `structuredContent` when a result has it. Every
/// tool that returns page text must therefore reach a client like that with the text intact.
#[tokio::test]
async fn page_text_reaches_clients_that_prefer_structured_content() {
    use crate::common::{client_view, mcp_fixture_protocol};
    let origin = spawn_mcp_test_origin().await;
    let url = format!("{origin}/doc");
    let page = "Clean markdown via local fetch.";
    for protocol in ["2025-11-25", "2025-06-18", "2025-03-26"] {
        for (tool, args, copies) in [
            ("pleb_fetch", json!({"url": url}), 1),
            (
                "pleb_fetch",
                json!({"requests": [{"url": url}, {"url": format!("{url}?second")}, {"url": url}]}),
                2,
            ),
            (
                "pleb_crawl",
                json!({"url": url, "max_pages": 1, "max_attempts": 1}),
                1,
            ),
            (
                "pleb_extract",
                json!({"content": format!("<main><h1>Guide</h1><p>{page}</p></main>"), "content_type": "text/html"}),
                1,
            ),
        ] {
            let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}});
            let reply = mcp_fixture_protocol(call, true, protocol).await;
            let result = &reply["result"];
            assert_eq!(result["isError"], false, "{reply}");
            assert_eq!(
                client_view(result).matches(page).count(),
                copies,
                "{protocol} {tool}: {reply}"
            );
            // Model APIs can reject an empty text block.
            for block in result["content"].as_array().unwrap() {
                assert_ne!(block["text"], "", "{protocol} {tool}: {reply}");
            }
        }
    }
}

#[tokio::test]
async fn structured_mcp_keeps_failed_batch_positions_and_discovery() {
    use crate::common::{mcp_fixture_call, schema_accepts_strict};
    use pleb::schema::{contract_catalog, SchemaOperation};
    let origin = spawn_mcp_test_origin().await;
    let url = format!("{origin}/doc");
    let missing = format!("{origin}/unavailable");
    for (tool, operation, args) in [
        (
            "pleb_fetch",
            SchemaOperation::Fetch,
            json!({"urls":[missing,url]}),
        ),
        (
            "pleb_fetch",
            SchemaOperation::Fetch,
            json!({"url":format!("{origin}/diagram-page"),"resources":"manifest"}),
        ),
        (
            "pleb_crawl",
            SchemaOperation::Crawl,
            json!({"url":url,"max_attempts":1,"max_pages":1,"scope":"article"}),
        ),
        (
            "pleb_map",
            SchemaOperation::Map,
            json!({"url":url,"max_attempts":1}),
        ),
    ] {
        let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}});
        let reply = mcp_fixture_call(call, true).await;
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{reply}");
        let meta = &if tool == "pleb_map" {
            result["structuredContent"].clone()
        } else {
            page_meta(result)
        };
        let catalog = contract_catalog(operation);
        let schema = &catalog["outputs"]["mcp_structured"];
        assert!(schema_accepts_strict(schema, schema, meta), "{meta}");
        match tool {
            "pleb_fetch" if args.get("urls").is_some() => {
                let items = &meta["items"];
                assert_eq!(items[0]["ok"], false, "{reply}");
                assert!(items[0]["kind"].is_string());
                assert_eq!(items[0]["url"], missing);
                assert_eq!(items[1]["url"], url);
                assert!(items[1]["strategy"].is_string());
                let texts = page_texts(result);
                assert_eq!(texts[0], "");
                assert!(texts[1].contains("Clean markdown"));
            }
            "pleb_fetch" => assert!(!meta["resources"].as_array().unwrap().is_empty(), "{reply}"),
            "pleb_crawl" => {
                assert_eq!(meta["scope"], "article");
                assert!(meta["pages"][0]["strategy"].is_string());
            }
            "pleb_map" => assert_eq!(result["content"], json!([])),
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn setup_supports_json_mcp_hosts_profile_public_only_snippet_and_symlink_binary() {
    let work = TempStateDir::new();
    let fake_home = work.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Symlink-preserving binary resolution + --print-mcp-json + --profile core --public-only.
    let bin_dir = work.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let symlink_pleb = bin_dir.join("pleb");
    std::os::unix::fs::symlink(pleb_bin, &symlink_pleb).unwrap();
    let snippet_out = Command::new(&symlink_pleb)
        .env("HOME", &fake_home)
        .env_remove("PLEB_SETUP_BINARY")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "setup",
            "--print-mcp-json",
            "--profile",
            "core",
            "--public-only",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        snippet_out.status.success(),
        "{}",
        String::from_utf8_lossy(&snippet_out.stderr)
    );
    let snippet: Value = serde_json::from_slice(&snippet_out.stdout).unwrap();
    assert_eq!(
        snippet["mcpServers"]["pleb"]["command"],
        symlink_pleb.display().to_string(),
        "must preserve symlink path rather than dereferencing: {snippet}"
    );
    assert_eq!(
        snippet["mcpServers"]["pleb"]["args"],
        json!(["mcp", "--profile", "core", "--public-only"])
    );

    // 2. Native atomic JSON writers for opencode, gemini, cursor, claude-desktop preserve sibling keys.
    let opencode_cfg = work.path().join("opencode/opencode.json");
    let gemini_cfg = work.path().join("gemini/settings.json");
    let cursor_cfg = work.path().join("cursor/mcp.json");
    let desktop_cfg = work
        .path()
        .join("claude-desktop/claude_desktop_config.json");
    for (p, seed) in [
        (
            &opencode_cfg,
            json!({"$schema":"https://opencode.ai/config.json","mcp":{"other":{"type":"local","command":["foo"],"enabled":true}}}),
        ),
        (
            &gemini_cfg,
            json!({"theme":"dark","mcpServers":{"other":{"command":"bar","args":[]}}}),
        ),
        (
            &cursor_cfg,
            json!({"mcpServers":{"existing":{"command":"baz"}}}),
        ),
        (&desktop_cfg, json!({"globalShortcut":"Cmd+K"})),
    ] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, serde_json::to_string_pretty(&seed).unwrap()).unwrap();
    }

    for (target, env_key, cfg_path, top_key) in [
        ("opencode", "PLEB_OPENCODE_CONFIG", &opencode_cfg, "mcp"),
        ("gemini", "PLEB_GEMINI_SETTINGS", &gemini_cfg, "mcpServers"),
        (
            "cursor",
            "PLEB_CURSOR_MCP_CONFIG",
            &cursor_cfg,
            "mcpServers",
        ),
        (
            "claude-desktop",
            "PLEB_CLAUDE_DESKTOP_CONFIG",
            &desktop_cfg,
            "mcpServers",
        ),
    ] {
        let out = Command::new(pleb_bin)
            .env("HOME", &fake_home)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_SETUP_BINARY", "/opt/homebrew/bin/pleb")
            .env(env_key, cfg_path)
            .args(["--state-dir"])
            .arg(&state_dir)
            .args([
                "--json",
                "setup",
                "--target",
                target,
                "--profile",
                "core",
                "--public-only",
                "--skip-skill",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "target {target} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["results"][0]["target"], target);
        assert_eq!(parsed["results"][0]["status"], "configured");

        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_path).unwrap()).unwrap();
        if target == "opencode" {
            assert_eq!(disk["mcp"]["other"]["type"], "local");
            assert_eq!(disk["mcp"]["pleb"]["type"], "local");
            assert_eq!(disk["mcp"]["pleb"]["enabled"], true);
            assert_eq!(
                disk["mcp"]["pleb"]["command"],
                json!([
                    "/opt/homebrew/bin/pleb",
                    "mcp",
                    "--profile",
                    "core",
                    "--public-only"
                ])
            );
        } else {
            assert_eq!(disk[top_key]["pleb"]["command"], "/opt/homebrew/bin/pleb");
            assert_eq!(
                disk[top_key]["pleb"]["args"],
                json!(["mcp", "--profile", "core", "--public-only"])
            );
        }

        // Repeat is idempotent (up_to_date).
        let again = Command::new(pleb_bin)
            .env("HOME", &fake_home)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_SETUP_BINARY", "/opt/homebrew/bin/pleb")
            .env(env_key, cfg_path)
            .args(["--state-dir"])
            .arg(&state_dir)
            .args([
                "--json",
                "setup",
                "--target",
                target,
                "--profile",
                "core",
                "--public-only",
                "--skip-skill",
            ])
            .output()
            .await
            .unwrap();
        assert!(again.status.success());
        let again_json: Value = serde_json::from_slice(&again.stdout).unwrap();
        assert_eq!(again_json["results"][0]["status"], "up_to_date");

        // --remove removes only pleb while keeping sibling servers and top-level keys.
        let rem = Command::new(pleb_bin)
            .env("HOME", &fake_home)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env(env_key, cfg_path)
            .args(["--state-dir"])
            .arg(&state_dir)
            .args(["--json", "setup", "--target", target, "--remove"])
            .output()
            .await
            .unwrap();
        assert!(rem.status.success());
        let rem_json: Value = serde_json::from_slice(&rem.stdout).unwrap();
        assert_eq!(rem_json["results"][0]["status"], "removed");
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_path).unwrap()).unwrap();
        assert!(after[top_key].get("pleb").is_none());
        if target == "gemini" {
            assert_eq!(after["theme"], "dark");
            assert_eq!(after["mcpServers"]["other"]["command"], "bar");
        }
    }
}

#[tokio::test]
async fn doctor_reports_healthy_warnings_and_hard_errors() {
    let work = TempStateDir::new();
    let fake_home = work.path().join("home");
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&fake_home).unwrap();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Fresh state with no credentials: exits 0 (warnings only, no hard errors) and never creates evidence/.
    let claude_settings = fake_home.join(".claude/settings.json");
    std::fs::create_dir_all(claude_settings.parent().unwrap()).unwrap();
    // Partial Claude hook (WebFetch only, missing WebSearch) -> doctor warns.
    std::fs::write(
        &claude_settings,
        r#"{"hooks":{"PreToolUse":[{"matcher":"WebFetch","hooks":[{"type":"command","command":"pleb hook claude-webfetch"}]}]}}"#,
    )
    .unwrap();

    let out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_SETTINGS", &claude_settings)
        .env_remove("BRAVE_API_KEY")
        .env_remove("TAVILY_API_KEY")
        .env_remove("SERPER_API_KEY")
        .env_remove("EXA_API_KEY")
        .env_remove("FIRECRAWL_API_KEY")
        .env_remove("SEARXNG_URL")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["doctor", "--json", "--no-daemon"])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "warnings-only doctor must exit 0: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert!(!state_dir.join("evidence").exists());
    let checks = report["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["name"] == "processes"));
    let hook_check = checks
        .iter()
        .find(|c| c["name"] == "claude_hooks")
        .expect("claude_hooks check present");
    assert_eq!(hook_check["status"], "warn");
    assert!(hook_check["remediation"]
        .as_str()
        .unwrap()
        .contains("pleb setup --target claude"));

    // Plain human output renders cleanly too.
    let plain = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_SETTINGS", &claude_settings)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["doctor", "--no-daemon"])
        .output()
        .await
        .unwrap();
    assert!(plain.status.success());
    let plain_text = String::from_utf8_lossy(&plain.stdout);
    assert!(plain_text.contains("pleb doctor"), "{plain_text}");
    assert!(plain_text.contains("Doctor: ok"), "{plain_text}");

    // 2. Corrupt credentials.json triggers a hard error (exit 1) while still reporting other checks.
    std::fs::create_dir_all(&state_dir).unwrap();
    let creds = state_dir.join("credentials.json");
    std::fs::write(&creds, "{not-valid-json").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let broken = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_SETTINGS", &claude_settings)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["doctor", "--json", "--no-daemon"])
        .output()
        .await
        .unwrap();
    assert_eq!(broken.status.code(), Some(1));
    let broken_report: Value = serde_json::from_slice(&broken.stdout).unwrap();
    assert_eq!(broken_report["ok"], false);
    let cred_check = broken_report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "credentials")
        .expect("credentials check present");
    assert_eq!(cred_check["status"], "error");
    assert!(broken_report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "evidence"));
}

#[cfg(unix)]
#[tokio::test]
async fn setup_antigravity_hooks_allow_read_tools_and_reverse_cleanly() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let work = TempStateDir::new();
    let fake_home = work.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // 1. Official `agy` CLI path via mock binary + hooks.json + narrow permissions.
    let agy_log = work.path().join("agy.log");
    let mock_agy = work.path().join("mock-agy.sh");
    std::fs::write(
        &mock_agy,
        format!(
            "#!/bin/sh\necho \"agy:$*\" >> \"{}\"\nexit 0\n",
            agy_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mock_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let agy_hooks = work.path().join("agy/hooks.json");
    let agy_settings = work.path().join("agy/settings.json");
    std::fs::create_dir_all(agy_hooks.parent().unwrap()).unwrap();
    std::fs::write(
        &agy_hooks,
        serde_json::to_string_pretty(&json!({
            "user-lint": {
                "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "type": "command", "command": "./lint.sh" }] }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &agy_settings,
        serde_json::to_string_pretty(&json!({
            "permissions": {
                "allow": ["command(git)"],
                "deny": ["command(sudo)"]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_AGY_BIN", &mock_agy)
        .env("PLEB_ANTIGRAVITY_HOOKS", &agy_hooks)
        .env("PLEB_ANTIGRAVITY_SETTINGS", &agy_settings)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "antigravity",
            "--profile",
            "core",
            "--allow-read-tools",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "antigravity setup failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["results"][0]["target"], "antigravity");
    assert_eq!(report["results"][0]["status"], "configured");
    assert_eq!(
        std::fs::read_to_string(&agy_log).unwrap().trim(),
        "agy:mcp add pleb -- /fake/bin/pleb mcp --profile core"
    );
    assert_eq!(report["antigravity_hook"]["status"], "configured");
    assert_eq!(report["antigravity_hook"]["mode"], "redirect");
    assert!(report["antigravity_hook"]["effect"]
        .as_str()
        .unwrap()
        .contains("search_web"));
    assert!(report["antigravity_hook"]["undo"]
        .as_str()
        .unwrap()
        .contains("--hooks fallback"));
    assert_eq!(report["permissions"][0]["target"], "antigravity");
    assert_eq!(report["permissions"][0]["status"], "configured");
    assert!(fake_home
        .join(".gemini/config/skills/pleb/SKILL.md")
        .is_file());

    let hooks_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_hooks).unwrap()).unwrap();
    assert!(
        hooks_disk.get("user-lint").is_some(),
        "must preserve sibling hooks"
    );
    assert_eq!(
        hooks_disk["pleb-websearch"]["PreToolUse"][0]["matcher"],
        "search_web"
    );
    assert_eq!(
        hooks_disk["pleb-websearch"]["PreToolUse"][0]["hooks"][0]["command"],
        "/fake/bin/pleb hook antigravity-websearch --mode redirect"
    );

    let settings_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_settings).unwrap()).unwrap();
    let allow = settings_disk["permissions"]["allow"].as_array().unwrap();
    assert!(allow.contains(&json!("command(git)")));
    assert!(allow.contains(&json!("mcp(pleb/pleb_fetch)")));
    assert!(allow.contains(&json!("mcp(pleb/pleb_search)")));
    assert!(allow.contains(&json!("mcp(pleb/pleb_status)")));
    assert!(!allow.contains(&json!("mcp(pleb/pleb_evidence)")));
    assert!(!allow.contains(&json!("mcp(pleb/*)")));
    assert_eq!(
        settings_disk["permissions"]["deny"],
        json!(["command(sudo)"])
    );

    // 2. End-to-end binary execution of `pleb hook antigravity-websearch` (redirect & fallback).
    let mut child = Command::new(pleb_bin)
        .args(["hook", "antigravity-websearch", "--mode", "redirect"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"toolCall":{"id":"c1","name":"search_web","args":{"query":"cronet http3","domain":"chromium.org"}},"hookEventName":"PreToolUse"}"#,
        )
        .await
        .unwrap();
    let hook_out = child.wait_with_output().await.unwrap();
    assert_eq!(
        hook_out.status.code(),
        Some(0),
        "Antigravity PreToolUse deny must exit 0 so Antigravity does not fail open"
    );
    let hook_json: Value = serde_json::from_slice(&hook_out.stdout).unwrap();
    assert_eq!(hook_json["decision"], "deny");
    assert!(hook_json["reason"]
        .as_str()
        .unwrap()
        .contains("pleb_search"));
    assert!(hook_json["reason"]
        .as_str()
        .unwrap()
        .contains("chromium.org"));

    // 3. `--remove` unregisters via `agy mcp remove`, strips pleb-websearch hook, and strips narrow rules.
    let rem = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_AGY_BIN", &mock_agy)
        .env("PLEB_ANTIGRAVITY_HOOKS", &agy_hooks)
        .env("PLEB_ANTIGRAVITY_SETTINGS", &agy_settings)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--json", "setup", "--target", "antigravity", "--remove"])
        .output()
        .await
        .unwrap();
    assert!(rem.status.success());
    let rem_json: Value = serde_json::from_slice(&rem.stdout).unwrap();
    assert_eq!(rem_json["results"][0]["status"], "removed");
    assert_eq!(rem_json["antigravity_hook"]["status"], "removed");
    assert_eq!(rem_json["permissions"][0]["status"], "removed");
    let hooks_after: Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_hooks).unwrap()).unwrap();
    assert!(hooks_after.get("pleb-websearch").is_none());
    assert!(hooks_after.get("user-lint").is_some());
    let settings_after: Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_settings).unwrap()).unwrap();
    assert_eq!(
        settings_after["permissions"]["allow"],
        json!(["command(git)"])
    );
    assert_eq!(
        settings_after["permissions"]["deny"],
        json!(["command(sudo)"])
    );

    // 4. Direct JSON fallback when `PLEB_ANTIGRAVITY_MCP_CONFIG` is set and Claude/Codex `--allow-read-tools`.
    let agy_mcp_cfg = work.path().join("agy/mcp_config.json");
    std::fs::write(
        &agy_mcp_cfg,
        serde_json::to_string_pretty(&json!({"mcpServers": {"other": {"command": "other"}}}))
            .unwrap(),
    )
    .unwrap();
    let json_fallback = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_ANTIGRAVITY_MCP_CONFIG", &agy_mcp_cfg)
        .env("PLEB_SETUP_BINARY", "/opt/homebrew/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "antigravity",
            "--hooks",
            "none",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(json_fallback.status.success());
    let agy_mcp_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_mcp_cfg).unwrap()).unwrap();
    assert_eq!(agy_mcp_disk["mcpServers"]["other"]["command"], "other");
    assert_eq!(
        agy_mcp_disk["mcpServers"]["pleb"]["command"],
        "/opt/homebrew/bin/pleb"
    );

    // Claude Code `--allow-read-tools` adds only the 6 read-only tools (never pleb_evidence) and reverses cleanly.
    let claude_settings = work.path().join("claude/settings.json");
    std::fs::create_dir_all(claude_settings.parent().unwrap()).unwrap();
    std::fs::write(
        &claude_settings,
        serde_json::to_string_pretty(&json!({"permissions": {"allow": ["Bash(git status)"]}}))
            .unwrap(),
    )
    .unwrap();
    let mock_claude = work.path().join("mock-claude.sh");
    std::fs::write(&mock_claude, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&mock_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let claude_allow = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CLAUDE_BIN", &mock_claude)
        .env("PLEB_CLAUDE_SETTINGS", &claude_settings)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "claude",
            "--hooks",
            "none",
            "--allow-read-tools",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(claude_allow.status.success());
    let claude_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_settings).unwrap()).unwrap();
    let claude_rules = claude_disk["permissions"]["allow"].as_array().unwrap();
    assert!(claude_rules.contains(&json!("Bash(git status)")));
    for tool in [
        "pleb_fetch",
        "pleb_search",
        "pleb_crawl",
        "pleb_map",
        "pleb_extract",
        "pleb_status",
    ] {
        assert!(claude_rules.contains(&json!(format!("mcp__pleb__{tool}"))));
    }
    assert!(!claude_rules.contains(&json!("mcp__pleb__pleb_evidence")));

    // Codex `--allow-read-tools` emits a non-mutating `not_needed` advisory instead of risky TOML surgery.
    let mock_codex = work.path().join("mock-codex.sh");
    std::fs::write(&mock_codex, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&mock_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let codex_cfg = work.path().join("codex/config.toml");
    std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
    std::fs::write(&codex_cfg, "# untouched user config\n").unwrap();
    let codex_allow = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("CODEX_HOME")
        .env("PLEB_CODEX_BIN", &mock_codex)
        .env("PLEB_CODEX_CONFIG", &codex_cfg)
        .env("PLEB_SETUP_BINARY", "/fake/bin/pleb")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args([
            "--json",
            "setup",
            "--target",
            "codex",
            "--allow-read-tools",
            "--skip-skill",
        ])
        .output()
        .await
        .unwrap();
    assert!(codex_allow.status.success());
    let codex_json: Value = serde_json::from_slice(&codex_allow.stdout).unwrap();
    assert_eq!(codex_json["permissions"][0]["target"], "codex");
    assert_eq!(codex_json["permissions"][0]["status"], "not_needed");
    assert_eq!(
        std::fs::read_to_string(&codex_cfg).unwrap(),
        "# untouched user config\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn doctor_inspects_codex_claude_and_antigravity_configs_readonly() {
    let work = TempStateDir::new();
    let fake_home = work.path().join("home");
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&fake_home).unwrap();
    let pleb_bin = env!("CARGO_BIN_EXE_pleb");

    // Create an MCP-exposed evidence collection so Codex evidence approval guidance triggers.
    let init_ev = Command::new(pleb_bin)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["evidence", "init", "audit", "--mcp-access", "read-write"])
        .output()
        .await
        .unwrap();
    assert!(init_ev.status.success());

    // Codex config with stale binary path and `default_tools_approval_mode = "prompt"`.
    let codex_cfg = work.path().join("codex/config.toml");
    std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
    let codex_before = r#"[mcp_servers.pleb]
command = "/nonexistent/old/pleb"
args = ["mcp"]
default_tools_approval_mode = "prompt"
"#;
    std::fs::write(&codex_cfg, codex_before).unwrap();

    // Claude config registered with stale binary, without hooks.
    let claude_cfg = work.path().join("claude.json");
    std::fs::write(
        &claude_cfg,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "pleb": { "command": "/nonexistent/claude/pleb", "args": ["mcp"] }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let claude_settings = work.path().join("claude-settings.json");
    std::fs::write(&claude_settings, "{}").unwrap();

    // Antigravity MCP disabled + stale hook binary.
    let agy_mcp = work.path().join("agy-mcp.json");
    std::fs::write(
        &agy_mcp,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "pleb": { "command": pleb_bin, "args": ["mcp"], "disabled": true }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let agy_hooks = work.path().join("agy-hooks.json");
    std::fs::write(
        &agy_hooks,
        serde_json::to_string_pretty(&json!({
            "pleb-websearch": {
                "PreToolUse": [{
                    "matcher": "search_web",
                    "hooks": [{ "type": "command", "command": "/nonexistent/agy/pleb hook antigravity-websearch --mode redirect" }]
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env_remove("CODEX_HOME")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CODEX_CONFIG", &codex_cfg)
        .env("PLEB_CLAUDE_CONFIG", &claude_cfg)
        .env("PLEB_CLAUDE_SETTINGS", &claude_settings)
        .env("PLEB_ANTIGRAVITY_MCP_CONFIG", &agy_mcp)
        .env("PLEB_ANTIGRAVITY_HOOKS", &agy_hooks)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["doctor", "--json", "--no-daemon"])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let diags = report["harness_diagnostics"].as_array().unwrap();
    let codes: Vec<(&str, &str)> = diags
        .iter()
        .map(|d| (d["target"].as_str().unwrap(), d["code"].as_str().unwrap()))
        .collect();
    assert!(codes.contains(&("codex", "stale_binary")), "{codes:?}");
    assert!(
        codes.contains(&("codex", "codex_prompt_blocks_read_tools")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("codex", "codex_evidence_requires_approval")),
        "{codes:?}"
    );
    assert!(codes.contains(&("claude", "stale_binary")), "{codes:?}");
    assert!(
        codes.contains(&("antigravity", "mcp_disabled")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("antigravity", "stale_hook_binary")),
        "{codes:?}"
    );
    assert_eq!(report["antigravity_hook"]["status"], "configured");
    // Claude MCP configured without hooks warns via claude_hooks check.
    let claude_hook_check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "claude_hooks")
        .unwrap();
    assert_eq!(claude_hook_check["status"], "warn");

    // Verify doctor never mutates config files.
    assert_eq!(std::fs::read_to_string(&codex_cfg).unwrap(), codex_before);

    // Also test blanket approval warning in Codex config.toml.
    std::fs::write(
        &codex_cfg,
        format!(
            "[mcp_servers.pleb]\ncommand = \"{pleb_bin}\"\nargs = [\"mcp\"]\ndefault_tools_approval_mode = \"approve\"\n"
        ),
    )
    .unwrap();
    let blanket_out = Command::new(pleb_bin)
        .env("HOME", &fake_home)
        .env("PATH", "")
        .env_remove("CODEX_HOME")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_CODEX_CONFIG", &codex_cfg)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["doctor", "--json", "--no-daemon"])
        .output()
        .await
        .unwrap();
    assert!(blanket_out.status.success());
    let blanket_report: Value = serde_json::from_slice(&blanket_out.stdout).unwrap();
    let blanket_codes: Vec<&str> = blanket_report["harness_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert!(
        blanket_codes.contains(&"codex_blanket_approval_includes_evidence"),
        "{blanket_codes:?}"
    );
}

#[tokio::test]
async fn mcp_status_emits_client_specific_hints_only_for_known_harnesses() {
    use crate::common::schema_accepts_strict;
    use pleb::schema::{contract_catalog, SchemaOperation};

    let state_dir = TempStateDir::new();
    let catalog = contract_catalog(SchemaOperation::Status);
    let schema = &catalog["outputs"]["mcp_status_json"];

    for (client_name, expected_substring) in [
        ("codex-cli", Some("readOnlyHint=true")),
        ("claude-code", Some("ToolSearch")),
        ("antigravity", Some("--target antigravity")),
        ("unknown-test-client", None),
    ] {
        let ctx = Arc::new(
            RuntimeContext::new(RuntimeConfig {
                state_dir: state_dir.path().to_path_buf(),
                use_daemon: false,
                no_web_bot_auth: true,
                cef_renderer_executable: Some(state_dir.path().join("missing-cef")),
                ..Default::default()
            })
            .unwrap(),
        );
        let (mut writer, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_in) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            serve_io(ctx, BufReader::new(server_in), server_out)
                .await
                .unwrap();
        });
        let mut reader = BufReader::new(client_in);

        let _ = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": client_name, "version": "1.0.0" }
                }
            }),
        )
        .await;
        let status_resp = send_rpc(
            &mut writer,
            &mut reader,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "pleb_status", "arguments": {} }
            }),
        )
        .await;
        assert_eq!(status_resp["result"]["isError"], false);
        let structured = &status_resp["result"]["structuredContent"];
        assert!(
            schema_accepts_strict(schema, schema, structured),
            "McpStatusJson schema must accept structuredContent for {client_name}: {structured}"
        );
        match expected_substring {
            Some(substr) => assert!(
                structured["client_hint"]
                    .as_str()
                    .is_some_and(|h| h.contains(substr)),
                "expected client_hint containing {substr:?} for {client_name}, got {structured}"
            ),
            None => assert!(
                structured.get("client_hint").is_none(),
                "unexpected client_hint for {client_name}: {structured}"
            ),
        }
        drop(writer);
        server_task.await.unwrap();
    }
}
