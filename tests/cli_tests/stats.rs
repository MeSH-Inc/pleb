use crate::common::{
    http_response, initialize_request, mcp_tool_call, send_rpc, write_executable, MockHttpResponse,
    MockHttpServer, PlebCmd, TempStateDir,
};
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
use std::path::Path;

fn pleb_cmd(state_dir: &Path) -> PlebCmd {
    PlebCmd::new(state_dir).with_state_dir_flag()
}

fn json_http(status: &str, body: Value) -> MockHttpResponse {
    MockHttpResponse::build(status, "application/json", &[], body.to_string().as_bytes())
}

fn write_storage_state(dir: &TempStateDir) -> std::path::PathBuf {
    let content =
        r#"{"cookies":[{"name":"sid","value":"secret","domain":"localhost","path":"/"}]}"#;
    #[cfg(unix)]
    return dir.write_private_file("auth.json", content);
    #[cfg(not(unix))]
    return dir.write_file("auth.json", content);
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
        (CredentialProvider::Parallel, "par-test-key"),
    ] {
        set_credential(state.path(), prov, key, CredentialStorage::File).unwrap();
    }

    // Mock search server serving Tavily, Serper, Exa, Firecrawl, and simulating 429 on Brave.
    let search_server = MockHttpServer::spawn(|req| match req.route() {
        "/tavily" => json_http(
            "200 OK",
            json!({
                "results": [
                    {"title": "Tavily Doc", "url": "https://example.org/shared", "content": "Shared result snippet"}
                ]
            }),
        ),
        "/serper" => json_http(
            "200 OK",
            json!({
                "organic": [
                    {"title": "Serper Doc", "link": "https://example.org/shared", "snippet": "Duplicate url"},
                    {"title": "Serper Two", "link": "https://example.org/two", "snippet": "Second"}
                ]
            }),
        ),
        "/exa" => json_http(
            "200 OK",
            json!({
                "results": [
                    {"title": "Exa Paper", "url": "https://example.org/exa", "text": "Semantic match"}
                ]
            }),
        ),
        "/firecrawl" => json_http(
            "200 OK",
            json!({
                "data": {
                    "web": [
                        {"title": "FC Hit", "url": "https://example.org/fc", "description": "Firecrawl"}
                    ]
                }
            }),
        ),
        "/parallel" => json_http(
            "200 OK",
            json!({
                "search_id": "search_stats",
                "session_id": "session_stats",
                "results": [
                    {"title": "Parallel Hit", "url": "https://example.org/parallel", "excerpts": ["Parallel excerpt"]}
                ]
            }),
        ),
        "/brave" => json_http("429 Too Many Requests", json!({"error": "rate limit"})),
        _ => MockHttpResponse::not_found(),
    })
    .await;
    let search_base = search_server.base_url();

    let endpoints = ProviderEndpoints {
        brave_url: format!("{search_base}/brave"),
        tavily_url: format!("{search_base}/tavily"),
        serper_url: format!("{search_base}/serper"),
        exa_url: format!("{search_base}/exa"),
        firecrawl_url: format!("{search_base}/firecrawl"),
        parallel_url: format!("{search_base}/parallel"),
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
        exclude_site: None,
        after: None,
        read_results: false,
        extra_snippets: false,
        budget: Some(BudgetPolicy::Ignore),
        no_cache: false,
        no_site_index: false,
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

    // 3b. Parallel limit=15 (fast mode) -> 1 + (15 - 10) = 6 credits ($0.006 -> round2 $0.01)
    opts.provider = SearchProvider::Parallel;
    search_with_endpoints(&ctx, "parallel query", &opts, &endpoints)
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
    let web_server = MockHttpServer::builder()
        .route(
            "/robots.txt",
            http_response(
                "200 OK",
                "text/plain",
                &[],
                b"User-agent: *\nDisallow: /private\n",
            ),
        )
        .route(
            "/page2",
            http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                page2_body.as_bytes(),
            ),
        )
        .route(
            "/blocked",
            http_response(
                "403 Forbidden",
                "text/html",
                &[("CF-Mitigated", "challenge")],
                b"<html><title>Just a moment...</title><body>Checking your browser</body></html>",
            ),
        )
        .route(
            "/article",
            http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Cache-Control", "public, max-age=3600")],
                large_body.as_bytes(),
            ),
        )
        .fallback(move |req| match req.route() {
            "/blocked" => MockHttpResponse::build(
                "403 Forbidden",
                "text/html",
                &[("CF-Mitigated", "challenge")],
                b"<html><title>Just a moment...</title><body>Checking your browser</body></html>",
            ),
            "/article" => MockHttpResponse::build(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Cache-Control", "public, max-age=3600")],
                large_body.as_bytes(),
            ),
            _ => MockHttpResponse::text("404 Not Found", "missing"),
        })
        .start()
        .await;
    let web_base = web_server.base_url();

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

    // Blocked fetch with secret query & fragment -> cloudflare_challenge counted + redacted in failure log
    let blocked_url = format!("{web_base}/blocked?token=topsecret123#frag");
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
        .output();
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
        .output();
    assert!(
        map_out.status.success(),
        "{}",
        String::from_utf8_lossy(&map_out.stderr)
    );

    // Offline extract via CLI
    let extract_out = pleb_cmd(state.path())
        .args(["extract", "--json", "-"])
        .stdin(b"<html><body><main><h1>Hello</h1><p>Clean body text.</p></main></body></html>")
        .output();
    assert!(extract_out.status.success());

    // Evidence init + list via CLI
    let ev_init = pleb_cmd(state.path())
        .args(["evidence", "init", "audit", "--json"])
        .output();
    assert!(ev_init.status.success());
    let ev_list = pleb_cmd(state.path())
        .args(["evidence", "list", "--json"])
        .output();
    assert!(ev_list.status.success());

    // MCP pleb_extract call -> counted under extract.mcp = 1
    let mut mcp_child = pleb_cmd(state.path())
        .args(["mcp", "--no-daemon"])
        .spawn_piped();
    let mut mcp_in = mcp_child.stdin.take().unwrap();
    let mut mcp_out_r = tokio::io::BufReader::new(mcp_child.stdout.take().unwrap());
    send_rpc(
        &mut mcp_in,
        &mut mcp_out_r,
        &initialize_request(1, "2025-06-18"),
    )
    .await;
    send_rpc(
        &mut mcp_in,
        &mut mcp_out_r,
        &mcp_tool_call(
            2,
            "pleb_extract",
            json!({
                "content_type": "text/html",
                "content": "<html><body><main><h1>MCP</h1><p>MCP body</p></main></body></html>"
            }),
        ),
    )
    .await;
    drop(mcp_in);
    let mcp_out = mcp_child.wait_with_output().await.unwrap();
    assert!(mcp_out.status.success());

    // Query `pleb stats --daily --json` via CLI!
    let stats_out = pleb_cmd(state.path())
        .args(["stats", "--daily", "--json"])
        .output();
    assert!(
        stats_out.status.success(),
        "pleb stats failed: {}",
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let report: Value = serde_json::from_slice(&stats_out.stdout).unwrap();

    // Verify search metrics
    assert_eq!(report["search"]["queries"]["total"], 7);
    assert_eq!(report["search"]["queries"]["succeeded"], 6);
    assert_eq!(report["search"]["queries"]["failed"], 1);
    assert_eq!(report["search"]["providers"]["tavily"]["credits"], 3); // 1 + 2
    assert_eq!(report["search"]["providers"]["serper"]["credits"], 2); // limit > 10
    assert_eq!(report["search"]["providers"]["firecrawl"]["credits"], 4); // 2 * ceil(15/10)
    assert_eq!(report["search"]["providers"]["parallel"]["credits"], 6); // fast: 1 + (15 - 10)
    assert_eq!(
        report["search"]["providers"]["parallel"]["estimated_usd"],
        0.01
    );
    assert_eq!(report["search"]["providers"]["exa"]["credits"], 1);
    assert_eq!(report["search"]["providers"]["exa"]["exa_lite_requests"], 1);
    assert_eq!(report["search"]["providers"]["brave"]["rate_limited"], 1);
    assert_eq!(report["search"]["providers"]["brave"]["credits"], 0);
    assert_eq!(report["search"]["total_credits"], 16);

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
    let text_out = pleb_cmd(state.path()).args(["stats", "--daily"]).output();
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("pleb stats"));
    assert!(text.contains("tavily"));
    assert!(text.contains("Daily breakdown"));

    // Privacy check:
    // - Aggregate ledger files (`YYYY-MM.json`, `journal.jsonl`) MUST NOT contain URLs, hosts, tokens, or queries.
    // - `failures.jsonl` MUST NOT contain query tokens, fragments, or search queries, while recording redacted failure diagnostics.
    for entry in std::fs::read_dir(state.path().join("stats")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let name = path.file_name().unwrap().to_string_lossy();
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !content.contains("topsecret123"),
                "leaked URL token in {path:?}"
            );
            assert!(
                !content.contains("#frag"),
                "leaked URL fragment in {path:?}"
            );
            assert!(
                !content.contains("secret search term"),
                "leaked search query in {path:?}"
            );
            if name != "failures.jsonl" {
                assert!(
                    !content.contains("127.0.0.1"),
                    "leaked hostname in aggregate ledger {path:?}"
                );
            }
        }
    }

    // Verify `pleb stats --failures --json` and plain text inspect the redacted failures.
    let fail_out = pleb_cmd(state.path())
        .args(["stats", "--failures", "--json"])
        .output();
    assert!(
        fail_out.status.success(),
        "pleb stats --failures failed: {}",
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let fail_json: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_json["failures"]["mode"], "on");
    assert_eq!(fail_json["failures"]["stored"], 2);
    let fail_entries = fail_json["failures"]["entries"].as_array().unwrap();
    assert_eq!(fail_entries.len(), 2);
    // Newest first: blocked fetch, then Brave 429 search provider failure.
    assert_eq!(fail_entries[0]["op"], "fetch");
    assert_eq!(fail_entries[0]["kind"], "cloudflare_challenge");
    assert_eq!(fail_entries[0]["status"], 403);
    assert_eq!(fail_entries[0]["target"], format!("{web_base}/blocked"));
    assert_eq!(fail_entries[1]["op"], "search");
    assert_eq!(fail_entries[1]["kind"], "rate_limited");
    assert_eq!(fail_entries[1]["status"], 429);
    assert_eq!(fail_entries[1]["target"], "provider:brave");

    let fail_text = pleb_cmd(state.path())
        .args(["stats", "--failures"])
        .output();
    assert!(fail_text.status.success());
    let fail_text_str = String::from_utf8_lossy(&fail_text.stdout);
    assert!(fail_text_str.contains("Recent Failures"));
    assert!(fail_text_str.contains("cloudflare_challenge"));
    assert!(fail_text_str.contains("provider:brave"));

    // Durability check: `pleb session clear` MUST wipe `failures.jsonl` while preserving `<state_dir>/stats/` rollups!
    let clear_out = pleb_cmd(state.path())
        .args(["session", "clear", "--json"])
        .output();
    assert!(clear_out.status.success());
    assert!(
        !state.path().join("stats/failures.jsonl").exists(),
        "pleb session clear must remove failures.jsonl"
    );
    let after_clear = query_stats(state.path(), &StatsQuery::default()).unwrap();
    assert_eq!(after_clear.search.as_ref().unwrap().total_credits, 16);
    assert_eq!(after_clear.fetch.as_ref().unwrap().stats.total, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_access_matches_offline_and_traversal_modes() {
    fn events(state: &TempStateDir) -> Vec<String> {
        std::fs::read_to_string(state.join("stats/journal.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                assert_eq!(row["e"]["surface"], "cli");
                assert_eq!(row["e"]["ok"], true);
                row["e"]["k"].as_str().unwrap().to_string()
            })
            .collect()
    }

    let server = MockHttpServer::spawn(|req| match req.route() {
        "/robots.txt" => {
            MockHttpResponse::build("200 OK", "text/plain", &[], b"User-agent: *\nAllow: /\n")
        }
        "/page" => {
            MockHttpResponse::html("<main><h1>Trace</h1><p>Local acquisition test.</p></main>")
        }
        _ => MockHttpResponse::build("404 Not Found", "text/plain", &[], b"no resource"),
    })
    .await;
    let url = format!("{}/page", server.localhost_url());
    let offline = TempStateDir::new();
    let out = pleb_cmd(offline.path())
        .args([
            "--json",
            "extract",
            "--url",
            &url,
            "--content-type",
            "text/html",
        ])
        .stdin(b"<main>Literal offline text.</main>".to_vec())
        .output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(events(&offline), ["extract"]);
    assert_eq!(server.hit_count(), 0, "the offline base URL was contacted");
    assert_eq!(std::fs::read_dir(offline.path()).unwrap().count(), 1);
    let anonymous = TempStateDir::new();
    let args = ["--json", "crawl", "--no-daemon", "--max-pages", "1", &url];
    let out = pleb_cmd(anonymous.path()).args(args).output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["pages"].as_array().unwrap().len(), 1);
    assert!(server.hits_for("/page") > 0);
    server.reset_recorded();
    let log = events(&anonymous);
    assert_eq!(log.iter().filter(|k| *k == "crawl").count(), 1);
    assert!(!anonymous.join("evidence").exists());

    let private = TempStateDir::new();
    let secrets = TempStateDir::new();
    let storage = write_storage_state(&secrets);
    let out = pleb_cmd(private.path())
        .args(args)
        .args([
            "--storage-state",
            storage.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
        ])
        .output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["pages"].as_array().unwrap().len(), 1);
    assert!(server.hits_for("/page") > 0);
    assert_eq!(std::fs::read_dir(private.path()).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_storage_state_fetch_never_touches_stats_dir() {
    let state = TempStateDir::new();
    let cookie_dir = TempStateDir::new();
    let storage_file = write_storage_state(&cookie_dir);

    let server = MockHttpServer::spawn(|_| {
        MockHttpResponse::html(
            "<html><body><main><h1>Private</h1><p>Authenticated content.</p></main></body></html>",
        )
    })
    .await;
    let localhost_url = format!("{}/dashboard", server.localhost_url());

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
        .output();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !state.path().join("stats").exists(),
        "authenticated fetch must never create or write <state_dir>/stats"
    );
}

#[test]
fn stats_cli_handles_empty_missing_state_reset_prune_and_invalid_args() {
    let missing = Path::new("/tmp/pleb-t-stats-does-not-exist-987654");
    let _ = std::fs::remove_dir_all(missing);
    let out = pleb_cmd(missing).args(["stats", "--json"]).output();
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
            error_kind: None,
            credits: 5,
            exa_variant: None,
            reported_cost_micro_usd: None,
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
        .output();
    assert!(prov.status.success());
    let prov_json: Value = serde_json::from_slice(&prov.stdout).unwrap();
    assert!(prov_json.get("search").is_some());
    assert!(prov_json.get("fetch").is_none());
    assert_eq!(prov_json["search"]["providers"]["brave"]["credits"], 5);

    // Prune strictly before 2026-12 removes 2026-10 only.
    let prune = pleb_cmd(state.path())
        .args(["stats", "reset", "--before", "2026-12", "--json"])
        .output();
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
        .output();
    assert!(reset.status.success());
    let reset_json: Value = serde_json::from_slice(&reset.stdout).unwrap();
    assert_eq!(reset_json["cleared_all"], true);
    assert_eq!(reset_json["months_removed"], json!(["2026-12"]));

    // Invalid invocations exit with code 6 (invalid_input).
    for bad in [
        vec!["stats", "--since", "bogus"],
        vec!["stats", "--month", "2026-13"],
        vec!["stats", "--section", "fetch", "--provider", "exa"],
        vec!["stats", "--section", "failures", "--provider", "exa"],
        vec!["stats", "--limit", "0"],
        vec!["stats", "--limit", "201"],
        vec!["stats", "--since", "7d", "reset"],
        vec!["stats", "--since", "7d", "config"],
        vec!["stats", "reset", "--before", "not-a-month"],
    ] {
        let res = pleb_cmd(state.path()).args(&bad).output();
        assert_eq!(
            res.status.code(),
            Some(6),
            "expected exit 6 for {bad:?}, got {:?} stderr={}",
            res.status.code(),
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failure_log_config_opt_out_host_mode_redaction_and_escalation_accounting() {
    let state = TempStateDir::new();

    let web_server = MockHttpServer::builder()
        .route(
            "/robots.txt",
            http_response("200 OK", "text/plain", &[], b"User-agent: *\nAllow: /\n"),
        )
        .fallback(|req| {
            if req.route() == "/waf" {
                MockHttpResponse::build(
                    "403 Forbidden",
                    "text/html",
                    &[("Server", "cloudflare")],
                    b"<html><title>Access Denied</title><body>Forbidden by WAF</body></html>",
                )
            } else {
                MockHttpResponse::not_found()
            }
        })
        .start()
        .await;
    let web_base = web_server.base_url();

    // 1. Default config is `on` (source: default) without creating config.json.
    let cfg_default = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "config", "--json"])
        .output();
    assert!(cfg_default.status.success());
    let cfg_json: Value = serde_json::from_slice(&cfg_default.stdout).unwrap();
    assert_eq!(cfg_json["failure_log"], "on");
    assert_eq!(cfg_json["source"], "default");
    assert!(!state.path().join("stats/config.json").exists());

    // 2. Opt out via `pleb stats config --failure-log off`.
    let opt_out = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "config", "--failure-log", "off", "--json"])
        .output();
    assert!(opt_out.status.success());
    let opt_out_json: Value = serde_json::from_slice(&opt_out.stdout).unwrap();
    assert_eq!(opt_out_json["failure_log"], "off");
    assert_eq!(opt_out_json["source"], "config");

    // Failing fetches (404 + explicit --render cef with CEF absent) still record sharper aggregate
    // error kinds (`http_404`, `cef_unavailable`) and strategy failure counts, but MUST NOT write `failures.jsonl`.
    let missing_url = format!("{web_base}/missing/secret-path?api_key=abc123#frag");
    let f404 = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["fetch", "--no-daemon", "--render", "cronet", &missing_url])
        .output();
    assert!(!f404.status.success());

    let fcef = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["fetch", "--no-daemon", "--render", "cef", &missing_url])
        .output();
    assert!(!fcef.status.success());
    assert!(
        !state.path().join("stats/failures.jsonl").exists(),
        "failures.jsonl must not be created while failure_log=off"
    );

    let agg_out = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "--section", "fetch", "--json"])
        .output();
    assert!(agg_out.status.success());
    let agg: Value = serde_json::from_slice(&agg_out.stdout).unwrap();
    assert_eq!(agg["fetch"]["errors"]["http_404"], 1);
    assert_eq!(agg["fetch"]["errors"]["cef_unavailable"], 1);
    assert_eq!(agg["fetch"]["strategies"]["cef"]["failed"], 1);

    // 3. Env override `PLEB_FAILURE_LOG=host` overrides persisted `off` and records origin-only (path stripped).
    let fhost = pleb_cmd(state.path())
        .env("PLEB_FAILURE_LOG", "host")
        .args(["fetch", "--no-daemon", "--render", "cronet", &missing_url])
        .output();
    assert!(!fhost.status.success());
    let host_fail = pleb_cmd(state.path())
        .env("PLEB_FAILURE_LOG", "host")
        .args(["stats", "--failures", "--json"])
        .output();
    assert!(host_fail.status.success());
    let host_json: Value = serde_json::from_slice(&host_fail.stdout).unwrap();
    assert_eq!(host_json["failures"]["mode"], "host");
    assert_eq!(host_json["failures"]["source"], "env");
    let entries = host_json["failures"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["kind"], "http_404");
    assert_eq!(entries[0]["target"], web_base);
    assert!(!entries[0]["target"].as_str().unwrap().contains("missing"));
    assert!(!entries[0]["target"].as_str().unwrap().contains("abc123"));

    // 4. `pleb session clear` clears `failures.jsonl` while preserving `stats/config.json` (`off`).
    let cleared = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["session", "clear", "--json"])
        .output();
    assert!(cleared.status.success());
    assert!(!state.path().join("stats/failures.jsonl").exists());
    let cfg_after = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "config", "--json"])
        .output();
    let cfg_after_json: Value = serde_json::from_slice(&cfg_after.stdout).unwrap();
    assert_eq!(cfg_after_json["failure_log"], "off");

    // 5. Re-enable (`on`) and verify:
    //    - `PLEB_FAILURE_LOG=off` suppresses recording even when config is `on`.
    //    - Offline `pleb extract` binary failure records `extract.errors["unsupported_content"]` and logs no local file path.
    let reenable = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "config", "--failure-log", "on", "--json"])
        .output();
    assert!(reenable.status.success());

    let env_off = pleb_cmd(state.path())
        .env("PLEB_FAILURE_LOG", "off")
        .args(["fetch", "--no-daemon", "--render", "cronet", &missing_url])
        .output();
    assert!(!env_off.status.success());
    assert!(!state.path().join("stats/failures.jsonl").exists());

    // Offline extract binary failure from a local file path -> path must NOT appear in failures.jsonl!
    let secret_bin = state.path().join("private-salary-dump.bin");
    std::fs::write(&secret_bin, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
    let ext_fail = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args([
            "extract",
            "--content-type",
            "image/png",
            secret_bin.to_str().unwrap(),
        ])
        .output();
    assert!(!ext_fail.status.success());

    // 6. Failed browser escalation accounting: fake failing CEF renderer on WAF 403 -> escalated=1, escalated_succeeded=0.
    #[cfg(unix)]
    {
        let fake_cef = state.path().join("fake-cef-fail.sh");
        write_executable(
            &fake_cef,
            &format!(
                "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL={}\n# PLEB_RENDERER_SANDBOX={}\n# PLEB_RENDERER_POLICY={}\n# PLEB_RENDERER_LIFECYCLE={}\nexit 99\n",
                pleb::transport::cef::EXPECTED_PROTOCOL,
                pleb::transport::cef::EXPECTED_SANDBOX_CAPABILITY,
                pleb::transport::cef::EXPECTED_POLICY_REVISION,
                pleb::transport::cef::EXPECTED_LIFECYCLE_CAPABILITY,
            ),
        );

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            cef_renderer_executable: Some(fake_cef),
            ..RuntimeConfig::default()
        })
        .unwrap();
        let waf_url = format!("{web_base}/waf?secret=zzz");
        let err = fetch_document(&ctx, &waf_url, &FetchOptions::default()).await;
        assert!(err.is_err());
    }

    let final_stats = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "--section", "all", "--failures", "--json"])
        .output();
    assert!(final_stats.status.success());
    let final_json: Value = serde_json::from_slice(&final_stats.stdout).unwrap();
    assert_eq!(final_json["extract"]["errors"]["unsupported_content"], 1);
    let fail_text = std::fs::read_to_string(state.path().join("stats/failures.jsonl")).unwrap();
    assert!(
        !fail_text.contains("private-salary-dump.bin"),
        "extract failure must never leak local file path"
    );
    assert!(
        !fail_text.contains("secret=zzz"),
        "fetch failure must never leak query string"
    );
    #[cfg(unix)]
    {
        assert_eq!(final_json["fetch"]["escalated"], 1);
        assert_eq!(
            final_json["fetch"]["escalated_succeeded"]
                .as_u64()
                .unwrap_or(0),
            0
        );
        assert_eq!(final_json["fetch"]["escalation_rescue_rate_pct"], 0.0);
        let newest = &final_json["failures"]["entries"][0];
        assert_eq!(newest["op"], "fetch");
        assert_eq!(newest["escalated"], true);
        assert_eq!(newest["strategy"], "cef");
        assert_eq!(newest["target"], format!("{web_base}/waf"));
    }

    // 7. `pleb stats reset --failures` clears only failures.jsonl while keeping aggregate counters and config.json.
    let reset_f = pleb_cmd(state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args(["stats", "reset", "--failures", "--json"])
        .output();
    assert!(reset_f.status.success());
    let reset_f_json: Value = serde_json::from_slice(&reset_f.stdout).unwrap();
    assert_eq!(reset_f_json["failures_cleared"], true);
    assert_eq!(reset_f_json["cleared_all"], false);
    assert!(!state.path().join("stats/failures.jsonl").exists());
    assert!(state.path().join("stats/config.json").is_file());
    let after_reset_f = query_stats(state.path(), &StatsQuery::default()).unwrap();
    assert!(after_reset_f.fetch.as_ref().unwrap().stats.failed >= 3);

    // 8. Authenticated failing fetch must never create or write stats/ or failures.jsonl.
    let auth_state = TempStateDir::new();
    let cookie_dir = TempStateDir::new();
    let storage_file = write_storage_state(&cookie_dir);
    let auth_404_url = format!("{}/missing", web_server.localhost_url());
    let auth_out = pleb_cmd(auth_state.path())
        .env_remove("PLEB_FAILURE_LOG")
        .args([
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--storage-state",
            storage_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &auth_404_url,
        ])
        .output();
    assert!(!auth_out.status.success());
    assert!(
        !auth_state.path().join("stats").exists(),
        "authenticated failing fetch must never create stats/ or failures.jsonl"
    );
}
