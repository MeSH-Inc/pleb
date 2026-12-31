use pleb::arguments::search::SearchArguments;
use pleb::search::{
    format_result_slice, format_search_status_line_with_count, is_image_url, SearchResponse,
    SearchResult, IMAGE_HIT_NOTE,
};
use serde_json::json;

#[test]
fn w2_w3_frozen_defaults_and_additive_open_serde_and_terminal_sanitization() {
    // 1. Frozen defaults remain limit=5 and extra_snippets=false (STABILITY.md §2).
    let plan = serde_json::from_value::<SearchArguments>(json!({ "query": "rust tokio" }))
        .unwrap()
        .validate()
        .unwrap();
    assert_eq!(plan.options.limit.as_usize(), 5);
    assert!(!plan.options.extra_snippets);

    // 2. Legacy SearchResult JSON omitting new optional fields deserializes cleanly.
    let legacy_hit: SearchResult = serde_json::from_value(json!({
        "title": "Docs",
        "url": "https://example.org/docs",
        "snippet": "Hello world",
        "extra_snippets": []
    }))
    .unwrap();
    assert!(!legacy_hit.is_image);
    assert_eq!(legacy_hit.note, None);

    // 3. Cached SearchResponse with estimated_credits=Some(0) serializes explicit 0 while omitting
    //    empty optional fields, and non-image results omit is_image / note.
    let cached = SearchResponse {
        provider: "parallel",
        providers_used: Vec::new(),
        results: vec![legacy_hit],
        timing_ms: 10,
        paced_ms: 0,
        collapsed_duplicates: 0,
        site_dropped_results: 0,
        fallback_from: Vec::new(),
        cached: true,
        estimated_credits: Some(0),
        surcharge_warning: None,
        warning: None,
        site_source: None,
        history_id: None,
    };
    let wire = serde_json::to_value(&cached).unwrap();
    assert_eq!(wire["estimated_credits"], json!(0));
    assert!(wire.get("surcharge_warning").is_none());
    assert!(wire.get("warning").is_none());
    assert!(wire["results"][0].get("is_image").is_none());
    assert!(wire["results"][0].get("note").is_none());

    // 4. Terminal formatting sanitizes ANSI escapes in warning / surcharge_warning / note.
    let mut noisy = cached;
    noisy.estimated_credits = Some(6);
    noisy.surcharge_warning = Some("limit=15\x1b[31m ALERT\x1b[0m".into());
    noisy.warning = Some("repeat\x1b[2J warn".into());
    noisy.results.push(SearchResult {
        title: "Chart".into(),
        url: "https://cdn.example.org/pricing.PNG?w=1200#top".into(),
        snippet: "chart".into(),
        published_date: None,
        extra_snippets: vec![],
        alternate_urls: vec![],
        is_image: true,
        note: Some("img\x1b[33m note".into()),
    });
    let status = format_search_status_line_with_count(&noisy, 2, 15);
    assert!(status.contains("Credits: 6"), "{status}");
    assert!(
        !status.contains('\x1b'),
        "ANSI leaked in status: {status:?}"
    );
    let slice = format_result_slice(&noisy.results);
    assert!(!slice.contains('\x1b'), "ANSI leaked in slice: {slice:?}");

    // 5. Image URL boundary guards.
    assert!(is_image_url(
        "https://cdn.example.org/pricing.PNG?w=1200#top"
    ));
    assert!(is_image_url("https://cdn.example.org/a/diagram.svg"));
    assert!(!is_image_url("https://cdn.example.org/pricing.png/"));
    assert!(!is_image_url("https://cdn.example.org/pricing.png.html"));
    assert!(!is_image_url("https://cdn.example.org/.svg"));
    assert!(!is_image_url(
        "https://cdn.example.org/view?asset=chart.png"
    ));
    assert!(!IMAGE_HIT_NOTE.is_empty());
}

#[test]
fn w1b_core_catalog_exposes_render_defers_urls_and_stays_under_4096_bytes() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let state = format!("/tmp/pleb-t-{}-w1b-core", std::process::id());
    let _ = std::fs::remove_dir_all(&state);
    std::fs::create_dir_all(&state).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", &state)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_DAEMON", "1")
        .args(["mcp", "--profile", "core"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pleb mcp --profile core");

    let mut stdin = child.stdin.take().unwrap();
    let max_id = "x".repeat(128);
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "verifier", "version": "1"}
            }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": max_id,
            "method": "tools/list",
            "params": {}
        })
    )
    .unwrap();
    drop(stdin);

    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&state);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<&[u8]> = out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(lines.len(), 2, "expected init + tools/list replies");
    let list_bytes = lines[1].len() + 1; // include trailing newline
    assert!(
        list_bytes < 4096,
        "core tools/list wire size {list_bytes} >= 4096 bytes"
    );
    let reply: serde_json::Value = serde_json::from_slice(lines[1]).unwrap();
    let tools = reply["result"]["tools"].as_array().unwrap();
    let fetch_tool = tools.iter().find(|t| t["name"] == "pleb_fetch").unwrap();
    let fetch_desc = fetch_tool["description"].as_str().unwrap();
    assert!(
        fetch_desc.contains("outline (+find) then sections"),
        "CORE_FETCH description must advertise outline (+find) then sections: {fetch_desc:?}"
    );
    let fetch_props = fetch_tool["inputSchema"]["properties"].as_object().unwrap();
    assert!(
        fetch_props.contains_key("render"),
        "CORE_FETCH missing render"
    );
    assert!(
        fetch_props.contains_key("urls"),
        "CORE_FETCH must expose urls public batching"
    );
    assert!(
        !fetch_props.contains_key("requests"),
        "CORE_FETCH must keep requests[] deferred to Full"
    );
    assert_eq!(
        fetch_props["urls"]["maxItems"],
        json!(10),
        "CORE_FETCH urls must cap batch size at 10"
    );
    assert!(
        fetch_tool["inputSchema"].get("required").is_none(),
        "CORE_FETCH must allow either url or urls without requiring url"
    );
    assert_eq!(
        fetch_props["render"]["enum"],
        json!(["auto", "cef", "cdp", "cronet"])
    );
    let render_desc = fetch_props["render"]["description"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        render_desc.contains("cef") && render_desc.contains("cdp") && render_desc.contains("url"),
        "render description must clarify cef vs cdp URL requirement: {render_desc:?}"
    );
    let outline_desc = fetch_props["outline"]["description"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        outline_desc.contains("find"),
        "outline description must advertise +find combinability: {outline_desc:?}"
    );
    let init_reply: serde_json::Value = serde_json::from_slice(lines[0]).unwrap();
    let init_instructions = init_reply["result"]["instructions"].as_str().unwrap();
    for needle in [
        "urls[]",
        "outline (+find)",
        "expected_sha256",
        "render:\"cef\"",
        "PLEB_CDP_URL",
        "representation_url",
    ] {
        assert!(
            init_instructions.contains(needle),
            "Core initialize.instructions missing {needle:?}: {init_instructions:?}"
        );
    }
    let search_tool = tools.iter().find(|t| t["name"] == "pleb_search").unwrap();
    let limit_desc = search_tool["inputSchema"]["properties"]["limit"]["description"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        limit_desc.contains("default 5") && limit_desc.contains("credit"),
        "unexpected limit hint: {limit_desc:?}"
    );
}

#[test]
fn a2_mcp_initialize_omits_status_onboarding_when_search_provider_is_configured() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let init_with = |env_extra: Option<(&str, &str)>| -> String {
        let state = format!(
            "/tmp/pleb-t-{}-a2init-{}",
            std::process::id(),
            env_extra.map_or("pending", |(k, _)| k)
        );
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(&state).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pleb"));
        cmd.env("PLEB_HOME", &state)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_DAEMON", "1")
            .env_remove("BRAVE_API_KEY")
            .env_remove("TAVILY_API_KEY")
            .env_remove("EXA_API_KEY")
            .env_remove("SERPER_API_KEY")
            .env_remove("FIRECRAWL_API_KEY")
            .env_remove("PARALLEL_API_KEY")
            .env_remove("SEARXNG_URL")
            .env_remove("PLEB_CREDENTIALS")
            .args(["mcp", "--profile", "core"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((k, v)) = env_extra {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn pleb mcp");
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "a2-test", "version": "1"}
                }
            })
        )
        .unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let _ = std::fs::remove_dir_all(&state);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        reply["result"]["instructions"].as_str().unwrap().to_owned()
    };

    let pending = init_with(None);
    assert!(
        pending.contains("search_onboarding"),
        "pending state must keep onboarding hint: {pending}"
    );

    let configured = init_with(Some(("PARALLEL_API_KEY", "test-key-configured")));
    assert!(
        !configured.contains("search_onboarding"),
        "configured state must omit status onboarding nudge: {configured}"
    );
    assert!(
        configured.contains("only for diagnostics"),
        "configured state must mark pleb_status diagnostics-only: {configured}"
    );
}

#[test]
fn p1_05_core_outline_and_sections_each_combine_with_find() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Simultaneous reads of one page may share a request, so the thread is left waiting for more.
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = "<!doctype html><html><head><title>Guide</title></head><body><main><h1>Guide</h1><h2>Quotas</h2><p>Monthly quota is 5000 credits.</p><h2>Limits</h2><p>Burst limit is 10 per second.</p></main></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let state = format!("/tmp/pleb-t-{}-p105-outline-find", std::process::id());
    let _ = std::fs::remove_dir_all(&state);
    std::fs::create_dir_all(&state).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", &state)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_DAEMON", "1")
        .args(["mcp", "--profile", "core"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pleb mcp --profile core");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let url = format!("http://127.0.0.1:{port}/guide");
    for req in [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "p105", "version": "1"}
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"url": url, "outline": true, "find": "5000 credits"}
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {"url": url, "sections": ["Quotas"], "find": ["10 per second", "annual"]}
            }
        }),
    ] {
        writeln!(stdin, "{req}").unwrap();
    }
    drop(stdin);

    let mut replies = std::collections::HashMap::new();
    for _ in 0..3 {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let reply = serde_json::from_str::<serde_json::Value>(&line).unwrap();
        let id = reply["id"].as_u64().expect("numeric JSON-RPC id");
        replies.insert(id, reply);
    }
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&state);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let outline_reply = &replies[&2];
    assert_eq!(outline_reply["result"]["isError"], false, "{outline_reply}");
    let text = outline_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        text.contains("Quotas") && text.contains("5000 credits"),
        "{text}"
    );

    let sections_reply = &replies[&3];
    assert_eq!(
        sections_reply["result"]["isError"], false,
        "{sections_reply}"
    );
    let content = sections_reply["result"]["content"].to_string();
    assert!(
        content.contains("5000 credits") && content.contains("10 per second"),
        "the section and the match outside it: {content}"
    );
    let metadata: serde_json::Value = serde_json::from_str(
        sections_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let find = &metadata["find_result"];
    assert_eq!(find["terms"][0]["total_matches"], 1, "{sections_reply}");
    assert_eq!(
        find["terms"][1]["certified_absent"], true,
        "{sections_reply}"
    );
}

#[tokio::test]
async fn c3_core_profile_executes_public_urls_batch_and_enforces_batch_guards() {
    use pleb::context::{McpProfile, RuntimeConfig, RuntimeContext};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn run_mcp_core_session(
        ctx: Arc<RuntimeContext>,
        requests: &[serde_json::Value],
    ) -> HashMap<u64, serde_json::Value> {
        let mut input = String::new();
        for req in requests {
            input.push_str(&req.to_string());
            input.push('\n');
        }
        let reader = tokio::io::BufReader::new(std::io::Cursor::new(input.into_bytes()));
        let mut output = Vec::new();
        pleb::mcp::serve_io(ctx, reader, &mut output).await.unwrap();
        let mut replies = HashMap::new();
        for line in String::from_utf8(output).unwrap().lines() {
            if line.trim().is_empty() {
                continue;
            }
            let val: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(id) = val.get("id").and_then(serde_json::Value::as_u64) {
                replies.insert(id, val);
            }
        }
        replies
    }

    let state = format!("/tmp/pleb-t-{}-core-urls", std::process::id());
    let _ = std::fs::remove_dir_all(&state);
    std::fs::create_dir_all(&state).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/a" => "<html><body><main><h1>Alpha</h1><p>Alpha batch clause 111.</p></main></body></html>",
                    "/b" => "<html><body><main><h1>Beta</h1><p>Beta batch clause 222.</p></main></body></html>",
                    _ => "not found",
                };
                let status = if matches!(path, "/a" | "/b") {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "core-urls-test", "version": "1"}
        }
    });
    let url_a = format!("http://{addr}/a");
    let url_b = format!("http://{addr}/b");

    // 1. Positive + negative guards in Core profile (with test loopback opt-in).
    let cfg = RuntimeConfig {
        state_dir: state.clone().into(),
        no_web_bot_auth: true,
        use_daemon: false,
        mcp_profile: McpProfile::Core,
        allow_local_mcp_batch_for_tests: true,
        cef_renderer_executable: Some(std::path::PathBuf::from(&state).join("missing-cef")),
        ..Default::default()
    };
    let ctx = Arc::new(RuntimeContext::new(cfg).unwrap());
    let replies = run_mcp_core_session(
        ctx,
        &[
            init_req.clone(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "pleb_fetch",
                    "arguments": {"urls": [url_a, url_b], "find": ["clause"]}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": {"urls": [url_a], "render": "cef"}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": {"urls": [url_a], "expected_sha256": "a".repeat(64)}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": {"url": url_a, "urls": [url_b]}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": {"requests": [{"url": url_a}]}}
            }),
        ],
    )
    .await;

    let batch_reply = &replies[&2];
    assert_eq!(
        batch_reply["result"]["isError"],
        json!(false),
        "{batch_reply}"
    );
    let content_parts = batch_reply["result"]["content"]
        .as_array()
        .expect("result.content array");
    let meta: serde_json::Value = serde_json::from_str(
        content_parts[0]["text"]
            .as_str()
            .expect("metadata JSON in content[0]"),
    )
    .expect("parse batch metadata JSON");
    let items = meta["items"].as_array().expect("metadata.items array");
    assert_eq!(items.len(), 2, "{batch_reply}");
    assert!(
        items.iter().all(|item| item["status_code"] == json!(200)),
        "{batch_reply}"
    );
    let texts: String = content_parts
        .iter()
        .skip(1)
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(texts.contains("Alpha batch clause 111"), "{texts}");
    assert!(texts.contains("Beta batch clause 222"), "{texts}");

    for id in [3u64, 4, 5, 6] {
        let err_reply = &replies[&id];
        assert_eq!(
            err_reply["error"]["code"],
            json!(-32602),
            "expected -32602 for guard id={id}, got {err_reply}"
        );
    }

    // 2. SSRF guard: without test loopback opt-in, Core `urls` rejects private/loopback hosts.
    let prod_cfg = RuntimeConfig {
        state_dir: state.clone().into(),
        no_web_bot_auth: true,
        use_daemon: false,
        mcp_profile: McpProfile::Core,
        allow_local_mcp_batch_for_tests: false,
        cef_renderer_executable: Some(std::path::PathBuf::from(&state).join("missing-cef")),
        ..Default::default()
    };
    let prod_ctx = Arc::new(RuntimeContext::new(prod_cfg).unwrap());
    let prod_replies = run_mcp_core_session(
        prod_ctx,
        &[
            init_req,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "pleb_fetch", "arguments": {"urls": [url_a]}}
            }),
        ],
    )
    .await;
    let ssrf_reply = &prod_replies[&2];
    assert_eq!(
        ssrf_reply["error"]["code"],
        json!(-32602),
        "Core urls batch must reject loopback/private hosts in production mode: {ssrf_reply}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&state);
}
