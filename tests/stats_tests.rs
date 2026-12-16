mod common;

use common::{initialize_request, scrub_proxy_env, TempStateDir};
use pleb::arguments::SearchLimit;
use pleb::auth::{set_credential, CredentialProvider, CredentialStorage};
use pleb::context::{CallerSurface, RuntimeConfig, RuntimeContext};
use pleb::fetch::{fetch_document, FetchOptions};
use pleb::policy::RenderMode;
use pleb::search::{
    search_with_endpoints, BudgetPolicy, ProviderEndpoints, SearchMode, SearchOptions,
    SearchProvider,
};
use pleb::stats::{
    query_stats, query_stats_at, record_event_at, EvidenceOpKind, ProviderCallOutcome, StatsEvent,
    StatsQuery, StatsWindow,
};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn pleb_cmd(state_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pleb"));
    scrub_proxy_env(&mut cmd);
    cmd.env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .arg("--state-dir")
        .arg(state_dir);
    cmd
}

async fn spawn_http_server(
    handler: impl Fn(String) -> (u16, &'static str, Vec<(&'static str, &'static str)>, String)
        + Send
        + Sync
        + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = std::sync::Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let h = handler.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (status, ct, extra_headers, body) = h(req);
                let mut resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra_headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&body);
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_search_credits_fallbacks_fetch_cache_crawl_map_extract_and_evidence() {
    let state = TempStateDir::new();

    // Configure local credentials via file vault (no Keychain in tests).
    for (prov, key) in [
        (CredentialProvider::Tavily, "tvly-test-key"),
        (CredentialProvider::Serper, "serper-test-key"),
        (CredentialProvider::Exa, "exa-test-key"),
        (CredentialProvider::Firecrawl, "fc-test-key"),
    ] {
        set_credential(state.path(), prov, key, CredentialStorage::File).unwrap();
    }

    // Mock search server serving Tavily, Serper, Exa, Firecrawl, and simulating 429 on Brave.
    let (search_base, search_task) = spawn_http_server(|req| {
        let first = req.lines().next().unwrap_or_default();
        if first.contains("/tavily") {
            let body = json!({
                "results": [
                    {"title": "Tavily Doc", "url": "https://example.org/shared", "content": "Shared result snippet"}
                ]
            })
            .to_string();
            (200, "application/json", vec![], body)
        } else if first.contains("/serper") {
            let body = json!({
                "organic": [
                    {"title": "Serper Doc", "link": "https://example.org/shared", "snippet": "Duplicate url"},
                    {"title": "Serper Two", "link": "https://example.org/two", "snippet": "Second"}
                ]
            })
            .to_string();
            (200, "application/json", vec![], body)
        } else if first.contains("/exa") {
            let body = json!({
                "results": [
                    {"title": "Exa Paper", "url": "https://example.org/exa", "text": "Semantic match"}
                ]
            })
            .to_string();
            (200, "application/json", vec![], body)
        } else if first.contains("/firecrawl") {
            let body = json!({
                "data": {
                    "web": [
                        {"title": "FC Hit", "url": "https://example.org/fc", "description": "Firecrawl"}
                    ]
                }
            })
            .to_string();
            (200, "application/json", vec![], body)
        } else if first.contains("/brave") {
            (429, "application/json", vec![], r#"{"error":"rate limit"}"#.into())
        } else {
            (404, "text/plain", vec![], "not found".into())
        }
    })
    .await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("{search_base}/brave"),
        tavily_url: format!("{search_base}/tavily"),
        serper_url: format!("{search_base}/serper"),
        exa_url: format!("{search_base}/exa"),
        firecrawl_url: format!("{search_base}/firecrawl"),
        ddg_url: format!("{search_base}/ddg"),
        usage: None,
    };

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        allow_local_page_cache_for_tests: true,
        ..RuntimeConfig::default()
    })
    .unwrap();

    // 1. Tavily basic (1 credit) and Tavily --extra-snippets (2 credits)
    let mut opts = SearchOptions {
        provider: SearchProvider::Tavily,
        limit: SearchLimit::default(),
        mode: SearchMode::Auto,
        freshness: None,
        site: None,
        extra_snippets: false,
        budget: Some(BudgetPolicy::Ignore),
    };
    search_with_endpoints(&ctx, "secret search term alpha", &opts, &endpoints)
        .await
        .unwrap();
    opts.extra_snippets = true;
    search_with_endpoints(&ctx, "secret search term beta", &opts, &endpoints)
        .await
        .unwrap();

    // 2. Serper limit=15 -> 2 credits
    opts.provider = SearchProvider::Serper;
    opts.extra_snippets = false;
    opts.limit = "15".parse().unwrap();
    search_with_endpoints(&ctx, "serper heavy query", &opts, &endpoints)
        .await
        .unwrap();

    // 3. Firecrawl limit=15 -> 2 * ceil(15/10) = 4 credits
    opts.provider = SearchProvider::Firecrawl;
    search_with_endpoints(&ctx, "firecrawl query", &opts, &endpoints)
        .await
        .unwrap();

    // 4. Exa (default lite -> 1 credit, exa_lite_requests = 1)
    opts.provider = SearchProvider::Exa;
    opts.limit = SearchLimit::default();
    search_with_endpoints(&ctx, "exa semantic query", &opts, &endpoints)
        .await
        .unwrap();

    // 5. Brave 429 rate-limited failure
    set_credential(
        state.path(),
        CredentialProvider::Brave,
        "brave-test-key",
        CredentialStorage::File,
    )
    .unwrap();
    opts.provider = SearchProvider::Brave;
    assert!(
        search_with_endpoints(&ctx, "brave rate limit query", &opts, &endpoints)
            .await
            .is_err()
    );

    // 6. Local web server for cacheable fetch, block, crawl, and map
    let large_body = format!(
        "<!doctype html><html><head><title>Guide</title></head><body>\
         <nav>{}</nav>\
         <main><h1>Architecture</h1><p>Key finding: connect_pool_v2 handles retries cleanly.</p>\
         <a href=\"/page2\">Page 2</a></main></body></html>",
        "<a href=\"/x\">nav item boilerplate</a>".repeat(80)
    );
    let page2_body = "<!doctype html><html><head><title>Page 2</title></head><body><main><h1>Page 2</h1><p>Second crawled page content.</p></main></body></html>".to_string();
    let (web_base, web_task) = spawn_http_server(move |req| {
        let first = req.lines().next().unwrap_or_default();
        if first.contains("GET /robots.txt ") {
            (
                200,
                "text/plain",
                vec![],
                "User-agent: *\nDisallow: /private\n".into(),
            )
        } else if first.contains("GET /page2 ") {
            (200, "text/html; charset=utf-8", vec![], page2_body.clone())
        } else if first.contains("GET /blocked ") {
            (
                403,
                "text/html",
                vec![("CF-Mitigated", "challenge")],
                "<html><title>Just a moment...</title><body>Checking your browser</body></html>"
                    .into(),
            )
        } else if first.contains("GET /article") {
            (
                200,
                "text/html; charset=utf-8",
                vec![("Cache-Control", "public, max-age=3600")],
                large_body.clone(),
            )
        } else {
            (404, "text/plain", vec![], "missing".into())
        }
    })
    .await;

    let mut fetch_opts = FetchOptions {
        render: RenderMode::Cronet,
        ..FetchOptions::default()
    };
    fetch_opts.extract.focus = Some("connect_pool_v2".into());
    let article_url = format!("{web_base}/article?token=topsecret123");
    let first_fetch = fetch_document(&ctx, &article_url, &fetch_opts)
        .await
        .unwrap();
    assert!(!first_fetch.cached);
    // Second fetch without secret query param hits the anonymous page cache!
    let cacheable_url = format!("{web_base}/article");
    let miss_fetch = fetch_document(&ctx, &cacheable_url, &fetch_opts)
        .await
        .unwrap();
    assert!(!miss_fetch.cached);
    let hit_fetch = fetch_document(&ctx, &cacheable_url, &fetch_opts)
        .await
        .unwrap();
    assert!(hit_fetch.cached);

    // Blocked fetch -> cloudflare_challenge error counted
    let blocked_url = format!("{web_base}/blocked");
    assert!(fetch_document(&ctx, &blocked_url, &fetch_opts)
        .await
        .is_err());

    // Crawl + Map via CLI (must NOT double-count into fetch.total!)
    let crawl_out = pleb_cmd(state.path())
        .args([
            "crawl",
            "--no-daemon",
            "--depth",
            "1",
            "--max-pages",
            "2",
            "--json",
            &cacheable_url,
        ])
        .output()
        .unwrap();
    assert!(
        crawl_out.status.success(),
        "{}",
        String::from_utf8_lossy(&crawl_out.stderr)
    );

    let map_out = pleb_cmd(state.path())
        .args([
            "map",
            "--no-daemon",
            "--no-sitemap",
            "--json",
            &cacheable_url,
        ])
        .output()
        .unwrap();
    assert!(
        map_out.status.success(),
        "{}",
        String::from_utf8_lossy(&map_out.stderr)
    );

    // Offline extract via CLI
    let mut extract_child = pleb_cmd(state.path())
        .args(["extract", "--json", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    extract_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"<html><body><main><h1>Hello</h1><p>Clean body text.</p></main></body></html>")
        .unwrap();
    let extract_out = extract_child.wait_with_output().unwrap();
    assert!(extract_out.status.success());

    // Evidence init + list via CLI
    let ev_init = pleb_cmd(state.path())
        .args(["evidence", "init", "audit", "--json"])
        .output()
        .unwrap();
    assert!(ev_init.status.success());
    let ev_list = pleb_cmd(state.path())
        .args(["evidence", "list", "--json"])
        .output()
        .unwrap();
    assert!(ev_list.status.success());

    // MCP pleb_extract call -> counted under extract.mcp = 1
    let mut mcp_child = pleb_cmd(state.path())
        .args(["mcp", "--no-daemon"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = mcp_child.stdin.take().unwrap();
        let init = initialize_request(1, "2025-06-18");
        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_extract",
                "arguments": {
                    "content_type": "text/html",
                    "content": "<html><body><main><h1>MCP</h1><p>MCP body</p></main></body></html>"
                }
            }
        });
        writeln!(stdin, "{init}").unwrap();
        writeln!(stdin, "{call}").unwrap();
    }
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());

    // Query `pleb stats --daily --json` via CLI!
    let stats_out = pleb_cmd(state.path())
        .args(["stats", "--daily", "--json"])
        .output()
        .unwrap();
    assert!(
        stats_out.status.success(),
        "pleb stats failed: {}",
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let report: Value = serde_json::from_slice(&stats_out.stdout).unwrap();

    // Verify search metrics
    assert_eq!(report["search"]["queries"]["total"], 6);
    assert_eq!(report["search"]["queries"]["succeeded"], 5);
    assert_eq!(report["search"]["queries"]["failed"], 1);
    assert_eq!(report["search"]["providers"]["tavily"]["credits"], 3); // 1 + 2
    assert_eq!(report["search"]["providers"]["serper"]["credits"], 2); // limit > 10
    assert_eq!(report["search"]["providers"]["firecrawl"]["credits"], 4); // 2 * ceil(15/10)
    assert_eq!(report["search"]["providers"]["exa"]["credits"], 1);
    assert_eq!(report["search"]["providers"]["exa"]["exa_lite_requests"], 1);
    assert_eq!(report["search"]["providers"]["brave"]["rate_limited"], 1);
    assert_eq!(report["search"]["providers"]["brave"]["credits"], 0);
    assert_eq!(report["search"]["total_credits"], 10);

    // Verify fetch metrics (exactly 4 standalone fetches — crawl/map must NOT double count!)
    assert_eq!(report["fetch"]["total"], 4);
    assert_eq!(report["fetch"]["succeeded"], 3);
    assert_eq!(report["fetch"]["failed"], 1);
    assert_eq!(report["fetch"]["cache_hits"], 1);
    assert!(report["fetch"]["estimated_tokens_saved"].as_u64().unwrap() > 0);
    assert_eq!(report["fetch"]["surgical"]["focus"], 4);
    assert_eq!(report["fetch"]["errors"]["cloudflare_challenge"], 1);

    // Verify crawl, map, extract (CLI + MCP), evidence
    assert_eq!(report["crawl"]["crawl"]["runs"], 1);
    assert!(report["crawl"]["crawl"]["pages_crawled"].as_u64().unwrap() >= 1);
    assert_eq!(report["crawl"]["map"]["runs"], 1);
    assert_eq!(report["extract"]["total"], 2);
    assert_eq!(report["extract"]["cli"], 1);
    assert_eq!(report["extract"]["mcp"], 1);
    assert_eq!(report["evidence"]["inits"], 1);
    assert_eq!(report["evidence"]["lists"], 1);
    assert_eq!(report["daily"].as_array().unwrap().len(), 1);

    // Verify human-readable text output works too.
    let text_out = pleb_cmd(state.path())
        .args(["stats", "--daily"])
        .output()
        .unwrap();
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("pleb stats"));
    assert!(text.contains("tavily"));
    assert!(text.contains("Daily breakdown"));

    // Privacy check: NO URL, query text, or token may exist anywhere in `<state_dir>/stats/`.
    for entry in std::fs::read_dir(state.path().join("stats")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !content.contains("topsecret123"),
                "leaked URL token in {path:?}"
            );
            assert!(
                !content.contains("secret search term"),
                "leaked search query in {path:?}"
            );
            assert!(
                !content.contains("127.0.0.1"),
                "leaked hostname in {path:?}"
            );
        }
    }

    // Durability check: `pleb session clear` MUST preserve `<state_dir>/stats/`!
    let clear_out = pleb_cmd(state.path())
        .args(["session", "clear", "--json"])
        .output()
        .unwrap();
    assert!(clear_out.status.success());
    let after_clear = query_stats(state.path(), &StatsQuery::default()).unwrap();
    assert_eq!(after_clear.search.as_ref().unwrap().total_credits, 10);
    assert_eq!(after_clear.fetch.as_ref().unwrap().stats.total, 4);

    search_task.abort();
    web_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_storage_state_fetch_never_touches_stats_dir() {
    let state = TempStateDir::new();
    let cookie_dir = TempStateDir::new();
    let storage_file = cookie_dir.path().join("auth.json");
    std::fs::write(
        &storage_file,
        r#"{"cookies":[{"name":"sid","value":"secret","domain":"localhost","path":"/"}]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&storage_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let (base, task) = spawn_http_server(|_| {
        (
            200,
            "text/html",
            vec![],
            "<html><body><main><h1>Private</h1><p>Authenticated content.</p></main></body></html>"
                .into(),
        )
    })
    .await;
    let localhost_url = format!("{}/dashboard", base.replace("127.0.0.1", "localhost"));

    let out = pleb_cmd(state.path())
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--storage-state",
            storage_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &localhost_url,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !state.path().join("stats").exists(),
        "authenticated fetch must never create or write <state_dir>/stats"
    );
    task.abort();
}

#[test]
fn stats_cli_handles_empty_missing_state_reset_prune_and_invalid_args() {
    let missing = Path::new("/tmp/pleb-t-stats-does-not-exist-987654");
    let _ = std::fs::remove_dir_all(missing);
    let out = pleb_cmd(missing)
        .args(["stats", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !missing.exists(),
        "pleb stats must not create a missing state_dir"
    );

    let state = TempStateDir::new();
    // Seed events in 2026-10 and 2026-12.
    let oct = pleb::search::state::days_from_civil(2026, 10, 15) as u64 * 86_400;
    let dec = pleb::search::state::days_from_civil(2026, 12, 16) as u64 * 86_400;
    record_event_at(
        state.path(),
        StatsEvent::SearchProvider {
            provider: "brave".into(),
            outcome: ProviderCallOutcome::Succeeded,
            credits: 5,
            exa_variant: None,
            paced_ms: 0,
            timing_ms: 120,
        },
        oct,
    );
    record_event_at(
        state.path(),
        StatsEvent::Evidence {
            surface: CallerSurface::Cli,
            op: EvidenceOpKind::Read,
            ok: true,
        },
        dec,
    );

    // `--provider brave` defaults to search-only section filtered to brave.
    let prov = pleb_cmd(state.path())
        .args(["stats", "--since", "all", "--provider", "brave", "--json"])
        .output()
        .unwrap();
    assert!(prov.status.success());
    let prov_json: Value = serde_json::from_slice(&prov.stdout).unwrap();
    assert!(prov_json.get("search").is_some());
    assert!(prov_json.get("fetch").is_none());
    assert_eq!(prov_json["search"]["providers"]["brave"]["credits"], 5);

    // Prune strictly before 2026-12 removes 2026-10 only.
    let prune = pleb_cmd(state.path())
        .args(["stats", "reset", "--before", "2026-12", "--json"])
        .output()
        .unwrap();
    assert!(prune.status.success());
    let prune_json: Value = serde_json::from_slice(&prune.stdout).unwrap();
    assert_eq!(prune_json["months_removed"], json!(["2026-10"]));
    let after_prune = query_stats_at(
        state.path(),
        &StatsQuery {
            window: StatsWindow::All,
            ..StatsQuery::default()
        },
        dec + 3_600,
    )
    .unwrap();
    assert_eq!(after_prune.search.as_ref().unwrap().total_credits, 0);
    assert_eq!(after_prune.evidence.as_ref().unwrap().reads, 1);

    // Full reset clears remaining data.
    let reset = pleb_cmd(state.path())
        .args(["stats", "reset", "--json"])
        .output()
        .unwrap();
    assert!(reset.status.success());
    let reset_json: Value = serde_json::from_slice(&reset.stdout).unwrap();
    assert_eq!(reset_json["cleared_all"], true);
    assert_eq!(reset_json["months_removed"], json!(["2026-12"]));

    // Invalid invocations exit with code 6 (invalid_input).
    for bad in [
        vec!["stats", "--since", "bogus"],
        vec!["stats", "--month", "2026-13"],
        vec!["stats", "--section", "fetch", "--provider", "exa"],
        vec!["stats", "--since", "7d", "reset"],
        vec!["stats", "reset", "--before", "not-a-month"],
    ] {
        let res = pleb_cmd(state.path()).args(&bad).output().unwrap();
        assert_eq!(
            res.status.code(),
            Some(6),
            "expected exit 6 for {bad:?}, got {:?} stderr={}",
            res.status.code(),
            String::from_utf8_lossy(&res.stderr)
        );
    }
}
