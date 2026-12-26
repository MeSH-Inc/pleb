mod common;
use common::TempStateDir;
use flate2::{write::GzEncoder, Compression};
use pleb::arguments::SearchLimit;
use pleb::auth::CredentialProvider;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::search::{
    build_brave_search_url, build_ddg_search_url, build_effective_query, civil_from_days,
    clean_ddg_url, clear_provider_cooldown, clear_search_state, days_from_civil,
    deduplicate_search_results, format_results, format_search_status_line, format_urls_only,
    is_lexical_needle, normalize_site, parse_brave_json, parse_ddg_html, parse_retry_after,
    parse_tavily_json, provider_health_summary, search_provider_statuses, search_with_endpoints,
    FallbackEntry, FallbackReason, Freshness, ProviderEndpoints, SearchMode, SearchOptions,
    SearchProvider, SearchResponse, SearchResult,
};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

static ENV_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

const ALL_CRED_ENV_VARS: &[&str] = &[
    "BRAVE_API_KEY",
    "TAVILY_API_KEY",
    "SERPER_API_KEY",
    "EXA_API_KEY",
    "FIRECRAWL_API_KEY",
    "SEARXNG_URL",
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn new(overrides: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::new();
        for &key in ALL_CRED_ENV_VARS
            .iter()
            .chain(&["PLEB_NO_KEYCHAIN", "PLEB_NO_HOME_CEF"])
        {
            saved.push((key, std::env::var(key).ok()));
            std::env::remove_var(key);
        }
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        for &(k, v) in overrides {
            std::env::set_var(k, v);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn test_ctx(state_dir: PathBuf) -> RuntimeContext {
    let cfg = RuntimeConfig {
        state_dir,
        timeout: Duration::from_secs(5),
        use_daemon: false,
        ..RuntimeConfig::default()
    };
    RuntimeContext::new(cfg).unwrap()
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Debug, Clone)]
struct MockHttpResponse {
    status_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockHttpResponse {
    fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status_line: format!("HTTP/1.1 {status} OK"),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into().into_bytes(),
        }
    }

    fn html(status: u16, body: impl Into<String>) -> Self {
        Self {
            status_line: format!("HTTP/1.1 {status} OK"),
            headers: vec![(
                "Content-Type".to_string(),
                "text/html; charset=utf-8".to_string(),
            )],
            body: body.into().into_bytes(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

async fn spawn_mock_server<F>(
    handler: F,
) -> (
    String,
    Arc<StdMutex<Vec<RecordedRequest>>>,
    tokio::task::JoinHandle<()>,
)
where
    F: Fn(&RecordedRequest, usize) -> MockHttpResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(StdMutex::new(Vec::new()));
    let recorded_clone = recorded.clone();
    let handler = Arc::new(handler);

    let handle = tokio::spawn(async move {
        let mut count = 0usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded_req = recorded_clone.clone();
            let handler_req = handler.clone();
            let idx = count;
            count += 1;
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end;
                loop {
                    let n = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = header_str.lines();
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let mut headers = HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let content_length: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let n = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(
                    &buf[header_end..(header_end + content_length).min(buf.len())],
                )
                .to_string();

                let req = RecordedRequest {
                    method,
                    target,
                    headers,
                    body,
                };
                let resp = handler_req(&req, idx);
                recorded_req.lock().unwrap().push(req);

                let mut raw = format!(
                    "{}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status_line,
                    resp.body.len()
                );
                for (k, v) in resp.headers {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.write_all(&resp.body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (
        format!("http://127.0.0.1:{}", addr.port()),
        recorded,
        handle,
    )
}

const DDG_FIXTURE: &str = r#"
<html>
<body>
<div class="results">
  <div class="result results_links results_links_deep web-result">
    <div class="result__body">
      <h2 class="result__title">
        <a class="result__a" href="//duckduckgo.com/y.js?ad_domain=ad.example">
          Sponsored Result
        </a>
      </h2>
      <div class="result__snippet">Ad copy</div>
    </div>
  </div>
  <div class="result results_links results_links_deep web-result">
    <div class="result__body">
      <h2 class="result__title">
        <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=abc123">
          Rust   Programming
          Language
        </a>
      </h2>
      <div class="result__snippet">
        A   language empowering   everyone to build reliable software.
      </div>
    </div>
  </div>
  <div class="result results_links results_links_deep web-result">
    <div class="result__body">
      <h2 class="result__title">
        <a class="result__a" href="https://doc.rust-lang.org/book/">
          The Rust Programming Language - Book
        </a>
      </h2>
      <div class="result__snippet">
        The official book on the Rust programming language.
      </div>
    </div>
  </div>
</div>
</body>
</html>
"#;

#[test]
fn parse_brave_json_extracts_extra_snippets_and_limits_results() {
    let payload = r#"{
      "web": {
        "results": [
          {
            "title": "<strong>First</strong> &amp; Best",
            "url": "https://a.example",
            "description": "<strong>Rust</strong> &amp; <em>&#x27;Cargo&#x27;</em> guide",
            "extra_snippets": ["  First <b>extra</b> line  ", ""]
          },
          { "title": "<b></b>", "url": "https://empty-title.example", "description": "skip" },
          { "title": "Second", "url": "https://b.example", "description": "Snippet B" },
          { "title": "Third", "url": "https://c.example", "description": "Snippet C" }
        ]
      }
    }"#;

    // Default (extra_snippets = false) suppresses extra_snippets even if Brave returns them.
    let compact = parse_brave_json(payload, 2, false).unwrap();
    assert_eq!(compact.len(), 2);
    assert!(compact[0].extra_snippets.is_empty());
    assert!(!serde_json::to_string(&compact[0])
        .unwrap()
        .contains("extra_snippets"));

    // Opt-in (extra_snippets = true) extracts and cleans extra_snippets.
    let results = parse_brave_json(payload, 2, true).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].title, "First & Best");
    assert_eq!(results[0].url, "https://a.example");
    assert_eq!(results[0].snippet, "Rust & 'Cargo' guide");
    assert_eq!(results[0].extra_snippets, vec!["First extra line"]);
    assert_eq!(results[1].title, "Second");
    assert!(results[1].extra_snippets.is_empty());

    let json = serde_json::to_string(&results).unwrap();
    assert!(json.contains("extra_snippets"));
    let second_only = serde_json::to_string(&results[1]).unwrap();
    assert!(!second_only.contains("extra_snippets"));
}

#[test]
fn parse_tavily_json_keeps_only_requested_excerpts() {
    for content in [
        "first chunk [...] second chunk [...] third chunk",
        "<b></b> [...] first chunk [...] second chunk [...] third chunk",
    ] {
        let payload = serde_json::json!({
            "results": [{"title": "Result", "url": "https://example.org", "content": content}]
        })
        .to_string();
        let compact = parse_tavily_json(&payload, 1, false).unwrap();
        let expanded = parse_tavily_json(&payload, 1, true).unwrap();

        assert_eq!(compact[0].snippet, "first chunk");
        assert!(compact[0].extra_snippets.is_empty());
        assert_eq!(expanded[0].snippet, "first chunk");
        assert_eq!(expanded[0].extra_snippets, ["second chunk", "third chunk"]);
    }
}

#[test]
fn parse_ddg_html_collapses_whitespace_filters_internal_links_and_unwraps_uddg() {
    let results = parse_ddg_html(DDG_FIXTURE, 5).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].title, "Rust Programming Language");
    assert_eq!(results[0].url, "https://rust-lang.org/");
    assert_eq!(
        results[0].snippet,
        "A language empowering everyone to build reliable software."
    );
    assert_eq!(results[1].url, "https://doc.rust-lang.org/book/");

    assert_eq!(
        clean_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fen.wikipedia.org%2Fwiki%2FRust_%28programming_language%29&rut=xyz"),
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
}

#[test]
fn search_query_normalization_freshness_urls_and_formatting() {
    assert_eq!(
        normalize_site("  HTTPS://docs.rs/tokio/ "),
        Some("docs.rs/tokio".to_string())
    );
    assert_eq!(normalize_site("  "), None);
    assert_eq!(
        build_effective_query("async spawn", Some("https://docs.rs/")),
        "site:docs.rs async spawn"
    );

    let brave_url = build_brave_search_url("rust", 5, Some(Freshness::Week), true);
    assert!(brave_url.contains("count=5"));
    assert!(brave_url.contains("freshness=pw"));
    assert!(brave_url.contains("extra_snippets=true"));

    let ddg_url = build_ddg_search_url("rust", Some(Freshness::Month));
    assert!(ddg_url.contains("df=m"));

    let empty = SearchResponse {
        provider: "brave",
        providers_used: vec![],
        results: vec![],
        timing_ms: 42,
        paced_ms: 0,
        collapsed_duplicates: 0,
        site_dropped_results: 0,
        fallback_from: vec![],
        cached: false,
        history_id: None,
    };
    assert_eq!(format_results(&empty), "No results found.");
    assert_eq!(format_urls_only(&empty), "");
    assert_eq!(
        format_search_status_line(&empty, 8),
        "Provider: brave | Results: 0/8 | Time: 42ms"
    );

    let populated = SearchResponse {
        provider: "tavily",
        providers_used: vec![],
        results: vec![
            SearchResult {
                title: "Example".to_string(),
                url: "https://example.com".to_string(),
                snippet: "A sample result".to_string(),
                published_date: Some("2024-05-22".to_string()),
                extra_snippets: vec!["More context".to_string()],
                alternate_urls: vec!["https://mirror.example/example".to_string()],
            },
            SearchResult {
                title: "Two".to_string(),
                url: "https://two.example".to_string(),
                snippet: "Second".to_string(),
                published_date: None,
                extra_snippets: vec![],
                alternate_urls: vec![],
            },
        ],
        timing_ms: 1410,
        paced_ms: 950,
        collapsed_duplicates: 2,
        site_dropped_results: 0,
        fallback_from: vec![FallbackEntry::new("brave", FallbackReason::RateLimited)],
        cached: false,
        history_id: None,
    };
    let formatted = format_results(&populated);
    assert!(formatted.contains("1. [Example](https://example.com) (2024-05-22)"));
    assert!(formatted.contains("2. [Two](https://two.example)\n"));
    assert!(formatted.contains("A sample result"));
    assert!(formatted.contains("> More context"));
    assert!(formatted.contains("Also at: https://mirror.example/example"));
    assert_eq!(
        format_urls_only(&populated),
        "https://example.com\nhttps://two.example"
    );
    assert_eq!(
        format_search_status_line(&populated, 8),
        "Provider: tavily (fallback from brave (rate_limited)) | Results: 2/8 (2 duplicates collapsed) | Paced: 950ms | Time: 1410ms"
    );
}

#[test]
fn pure_std_utc_calendar_and_retry_after_parsing() {
    for &(y, m, d) in &[
        (1970, 1, 1),
        (2000, 2, 29),
        (2024, 2, 29),
        (2026, 11, 26),
        (2030, 12, 31),
    ] {
        let days = days_from_civil(y, m, d);
        assert_eq!(civil_from_days(days), (y, m, d));
    }
    assert_eq!(days_from_civil(1970, 1, 1), 0);

    // Integer Retry-After clamped 5..=300
    assert_eq!(parse_retry_after("0", 1_000), Some(5));
    assert_eq!(parse_retry_after("42", 1_000), Some(42));
    assert_eq!(parse_retry_after("999", 1_000), Some(300));

    // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT == 784111777
    let target = (days_from_civil(1994, 11, 6) as u64) * 86_400 + 8 * 3600 + 49 * 60 + 37;
    assert_eq!(target, 784_111_777);
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", target - 90),
        Some(90)
    );
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", target - 500),
        Some(300)
    );
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", target + 100),
        Some(5)
    );
    assert_eq!(parse_retry_after("not-a-date", target), None);
    assert_eq!(
        parse_retry_after("Sun, 31 Feb 2026 08:49:37 GMT", target),
        None
    );
}

#[test]
fn strict_lexical_needle_detector_boundaries() {
    // Positive lexical needles
    assert!(is_lexical_needle("\"exact phrase\""));
    assert!(is_lexical_needle("find std::sync::Arc usage"));
    assert!(is_lexical_needle("rust E0382 borrow checker"));
    assert!(is_lexical_needle("socket ERR_CONNECTION_REFUSED"));
    assert!(is_lexical_needle("crash at 0xdeadbeef"));
    assert!(is_lexical_needle("check src/search/mod.rs"));
    assert!(is_lexical_needle("tokio-rs/tokio spawn"));

    // Negative (must NOT trigger Exact)
    assert!(!is_lexical_needle("\"\""));
    assert!(!is_lexical_needle("\"   \""));
    assert!(!is_lexical_needle("release 2026/11 notes"));
    assert!(!is_lexical_needle("50/50 split test"));
    assert!(!is_lexical_needle("pros/cons of rust"));
    assert!(!is_lexical_needle("and/or semantics"));
    assert!(!is_lexical_needle("ci/cd pipeline"));
    assert!(!is_lexical_needle("true/false flag"));
    assert!(!is_lexical_needle("yes/no prompt"));
    assert!(!is_lexical_needle("read/write lock"));
    assert!(!is_lexical_needle("input/output stream"));
    assert!(!is_lexical_needle("20x20 grid matrix"));
    assert!(!is_lexical_needle("how does rust async work"));
    assert!(!is_lexical_needle("code E03821 extra digit"));

    // Diagnostic tokens an agent pastes from a failure route as exact.
    for needle in [
        "java.lang.NullPointerException spring boot",
        "ModuleNotFoundError: No module named numpy",
        "ECONNREFUSED 127.0.0.1:5432",
        "CVE-2024-3094 xz",
        "cve-2021-44228 log4j",
        "TS2345 argument of type",
        "LNK2019 unresolved external",
        "panic at main.rs:42",
    ] {
        assert!(is_lexical_needle(needle), "{needle}");
    }
    // Prose that merely contains a slash, a capital word, or a time stays general.
    for prose in [
        "how does async/await work in python",
        "TCP/IP vs OSI",
        "HTTP/2 multiplexing explained",
        "HTTP/1.1 keep-alive",
        "i/o bound vs cpu bound",
        "ERROR handling best practices",
        "EMAIL templates",
        "Error handling in rust",
        "meeting at 10:30",
        "version 1.2:3 notes",
    ] {
        assert!(!is_lexical_needle(prose), "{prose}");
    }
}

#[tokio::test]
async fn tavily_serper_exa_searxng_protocol_and_mapping() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    let (tavily_base, tavily_reqs, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "results": [
                {
                  "title": "<b>Tokio</b> Spawn",
                  "url": "https://docs.rs/tokio/latest/tokio/fn.spawn.html",
                  "content": "First chunk text [...] Second <em>chunk</em> [...] Third chunk"
                }
              ]
            }"#,
        )
    })
    .await;

    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "organic": [
                {
                  "title": "Rust E0382",
                  "link": "https://doc.rust-lang.org/error_codes/E0382.html",
                  "snippet": "Borrow of moved value",
                  "sitelinks": [
                    { "title": "Ownership", "link": "https://doc.rust-lang.org/book/ch04.html", "snippet": "Move semantics" },
                    { "title": "Clone", "link": "https://doc.rust-lang.org/std/clone/" }
                  ]
                }
              ]
            }"#,
        )
    })
    .await;

    let (exa_base, exa_reqs, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "results": [
                {
                  "title": "Local-First CRDTs",
                  "url": "https://inkandswitch.com/local-first/",
                  "highlights": ["Primary highlight", "Secondary highlight"],
                  "text": "Fallback body text"
                },
                {
                  "url": "https://www.inkandswitch.com/crdt/",
                  "text": "Fallback text only"
                }
              ]
            }"#,
        )
    })
    .await;

    let (searx_base, searx_reqs, searx_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "results": [
                { "title": "One", "url": "https://one.example", "content": "First" },
                { "title": "Two", "url": "https://two.example", "content": "Second" },
                { "title": "Three", "url": "https://three.example", "content": "Third" }
              ]
            }"#,
        )
    })
    .await;

    // Pass trailing /search/ on SEARXNG_URL to verify normalization avoids /search/search
    let searx_with_suffix = format!("{searx_base}/search/");
    let _env = EnvGuard::new(&[
        ("TAVILY_API_KEY", "tvly-test-key"),
        ("SERPER_API_KEY", "serper-test-key"),
        ("EXA_API_KEY", "exa-test-key"),
        ("SEARXNG_URL", &searx_with_suffix),
    ]);

    let endpoints = ProviderEndpoints {
        tavily_url: format!("{tavily_base}/search"),
        serper_url: format!("{serper_base}/search"),
        exa_url: format!("{exa_base}/search"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());

    // 1. Tavily with --site path + --extra-snippets + --freshness
    let resp = search_with_endpoints(
        &ctx,
        "spawn task",
        &SearchOptions {
            limit: SearchLimit::new(5).unwrap(),
            provider: SearchProvider::Tavily,
            freshness: Some(Freshness::Week),
            site: Some("https://docs.rs/tokio/".to_string()),
            extra_snippets: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "tavily");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].title, "Tokio Spawn");
    assert_eq!(resp.results[0].snippet, "First chunk text");
    assert_eq!(
        resp.results[0].extra_snippets,
        vec!["Second chunk", "Third chunk"]
    );
    let treq = tavily_reqs.lock().unwrap()[0].clone();
    assert_eq!(treq.method, "POST");
    assert_eq!(
        treq.headers.get("authorization").map(String::as_str),
        Some("Bearer tvly-test-key")
    );
    let tbody: serde_json::Value = serde_json::from_str(&treq.body).unwrap();
    assert_eq!(tbody["max_results"], 5);
    assert_eq!(tbody["search_depth"], "advanced");
    assert_eq!(tbody["chunks_per_source"], 3);
    assert_eq!(tbody["time_range"], "week");
    assert_eq!(tbody["include_domains"], serde_json::json!(["docs.rs"]));
    assert_eq!(tbody["query"], "site:docs.rs/tokio spawn task");

    // 2. Serper with --extra-snippets + --freshness
    let resp = search_with_endpoints(
        &ctx,
        "E0382",
        &SearchOptions {
            limit: SearchLimit::new(4).unwrap(),
            provider: SearchProvider::Serper,
            freshness: Some(Freshness::Month),
            extra_snippets: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "serper");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(
        resp.results[0].url,
        "https://doc.rust-lang.org/error_codes/E0382.html"
    );
    assert_eq!(
        resp.results[0].extra_snippets,
        vec![
            "Ownership: Move semantics",
            "Clone (https://doc.rust-lang.org/std/clone/)"
        ]
    );
    let sreq = serper_reqs.lock().unwrap()[0].clone();
    assert_eq!(
        sreq.headers.get("x-api-key").map(String::as_str),
        Some("serper-test-key")
    );
    let sbody: serde_json::Value = serde_json::from_str(&sreq.body).unwrap();
    assert_eq!(sbody["num"], 4);
    assert_eq!(sbody["tbs"], "qdr:m");

    // 3. Exa with --extra-snippets + --freshness + host-only --site
    let resp = search_with_endpoints(
        &ctx,
        "local-first crdt",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Exa,
            freshness: Some(Freshness::Day),
            site: Some("https://inkandswitch.com/".to_string()),
            extra_snippets: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "exa");
    assert_eq!(resp.results.len(), 2);
    assert_eq!(resp.results[0].snippet, "Primary highlight");
    assert_eq!(resp.results[0].extra_snippets, vec!["Secondary highlight"]);
    assert_eq!(resp.results[1].title, "https://www.inkandswitch.com/crdt/");
    assert_eq!(resp.results[1].snippet, "Fallback text only");
    let ereq = exa_reqs.lock().unwrap()[0].clone();
    assert_eq!(
        ereq.headers.get("x-api-key").map(String::as_str),
        Some("exa-test-key")
    );
    let ebody: serde_json::Value = serde_json::from_str(&ereq.body).unwrap();
    assert_eq!(ebody["numResults"], 3);
    // `lite` unless PLEB_EXA_SEARCH_TYPE=auto (docs/39).
    assert_eq!(ebody["type"], "lite");
    assert_eq!(ebody["contents"]["highlights"]["maxCharacters"], 1200);
    assert!(ebody["contents"]["highlights"]
        .get("numSentences")
        .is_none());
    assert!(ebody["startPublishedDate"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        ebody["includeDomains"],
        serde_json::json!(["inkandswitch.com"])
    );
    assert_eq!(ebody["query"], "local-first crdt");

    // 4. SearXNG URL normalization + client-side .take(limit)
    let resp = search_with_endpoints(
        &ctx,
        "rust",
        &SearchOptions {
            limit: SearchLimit::new(2).unwrap(),
            provider: SearchProvider::Searxng,
            freshness: Some(Freshness::Day),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "searxng");
    assert_eq!(resp.results.len(), 2);
    let xreq = &searx_reqs.lock().unwrap()[0];
    assert!(xreq.target.starts_with("/search?format=json&"));
    assert!(!xreq.target.contains("/search/search"));
    assert!(xreq.target.contains("pageno=1"));
    assert!(xreq.target.contains("time_range=day"));

    tavily_srv.abort();
    serper_srv.abort();
    exa_srv.abort();
    searx_srv.abort();
}

#[tokio::test]
async fn ddg_202_and_anomaly_challenge_record_15s_cooldown() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();
    let _env = EnvGuard::new(&[]);

    let (ddg_base, _reqs, ddg_srv) = spawn_mock_server(|_, idx| {
        if idx == 0 {
            MockHttpResponse::html(202, "<html><body>accepted</body></html>")
        } else {
            MockHttpResponse::html(
                200,
                "<html><body><div class='anomaly-modal'>Unfortunately, bots use DuckDuckGo too.</div></body></html>",
            )
        }
    })
    .await;

    let endpoints = ProviderEndpoints {
        ddg_url: format!("{ddg_base}/html/"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());

    // HTTP 202 -> error + 15s cooldown
    let err = search_with_endpoints(
        &ctx,
        "rust",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::DuckDuckGo,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("202"));
    let summary = provider_health_summary(&state_dir).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ddg_entry = summary.get("duckduckgo").unwrap();
    assert_eq!(ddg_entry.last_error_status, Some(202));
    let rem = ddg_entry.cooldown_until_epoch_secs.saturating_sub(now);
    assert!(
        (10..=16).contains(&rem),
        "expected ~15s cooldown, got {rem}s"
    );

    clear_search_state(&state_dir).unwrap();

    // HTTP 200 anomaly challenge with empty results -> error + 15s cooldown
    let err = search_with_endpoints(
        &ctx,
        "rust",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::DuckDuckGo,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("challenge"));
    let summary = provider_health_summary(&state_dir).unwrap();
    let ddg_entry = summary.get("duckduckgo").unwrap();
    let rem = ddg_entry.cooldown_until_epoch_secs.saturating_sub(now);
    assert!(
        (10..=16).contains(&rem),
        "expected ~15s cooldown, got {rem}s"
    );

    ddg_srv.abort();
}

#[tokio::test]
async fn cooldown_classification_retry_after_and_key_fingerprint_invalidation() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    let (brave_base, brave_reqs, brave_srv) = spawn_mock_server(|req, _| {
        let token = req
            .headers
            .get("x-subscription-token")
            .map(String::as_str)
            .unwrap_or("");
        match token {
            "key-429-int" => MockHttpResponse::json(429, r#"{"error":"rate"}"#)
                .with_header("Retry-After", "45"),
            "key-429-date" => {
                // Target ~120s in the future as IMF-fixdate
                let target = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + 120;
                let (y, m, d) = civil_from_days((target / 86_400) as i64);
                let rem = target % 86_400;
                let months = [
                    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov",
                    "Dec",
                ];
                let imf = format!(
                    "Thu, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT",
                    months[(m - 1) as usize],
                    rem / 3600,
                    (rem % 3600) / 60,
                    rem % 60
                );
                MockHttpResponse::json(429, r#"{"error":"rate"}"#).with_header("Retry-After", imf)
            }
            "key-401" => MockHttpResponse::json(401, r#"{"error":"unauthorized"}"#),
            "key-432" => MockHttpResponse::json(432, r#"{"error":"plan limit"}"#),
            "key-403-waf" => MockHttpResponse::html(403, "<html>Cloudflare WAF</html>"),
            "key-400" => MockHttpResponse::json(400, r#"{"error":"bad query"}"#),
            _ => MockHttpResponse::json(
                200,
                r#"{"web":{"results":[{"title":"Brave OK","url":"https://brave.example","description":"ok"}]}}"#,
            ),
        }
    })
    .await;

    let (tavily_base, _tavily_reqs, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Tavily Fallback","url":"https://tavily.example","content":"ok"}]}"#,
        )
    })
    .await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());

    // 1. 429 with integer Retry-After: 45
    {
        let _env = EnvGuard::new(&[
            ("BRAVE_API_KEY", "key-429-int"),
            ("TAVILY_API_KEY", "tvly-ok"),
        ]);
        let resp = search_with_endpoints(
            &ctx,
            "general query",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Auto,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "tavily");
        let statuses = search_provider_statuses(&state_dir).unwrap();
        let rem = statuses["brave"].cooldown_remaining_secs;
        assert!(
            (40..=46).contains(&rem),
            "expected ~45s cooldown, got {rem}s"
        );
    }

    // 1b. 429 with IMF-fixdate Retry-After (~120s)
    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-429-date")]);
        let _ = search_with_endpoints(
            &ctx,
            "date retry",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Brave,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap_err();
        let statuses = search_provider_statuses(&state_dir).unwrap();
        let rem = statuses["brave"].cooldown_remaining_secs;
        assert!(
            (110..=125).contains(&rem),
            "expected ~120s IMF-fixdate cooldown, got {rem}s"
        );
    }

    // 1c. 432 plan limit -> 86_400s cooldown
    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-432")]);
        let _ = search_with_endpoints(
            &ctx,
            "quota limit",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Brave,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap_err();
        let statuses = search_provider_statuses(&state_dir).unwrap();
        assert!(statuses["brave"].cooldown_remaining_secs > 80_000);
        assert_eq!(statuses["brave"].last_error_status, Some(432));
    }

    // 2. 401 -> 86_400s cooldown; Auto skips Brave; rotating key invalidates cooldown immediately!
    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-401"), ("TAVILY_API_KEY", "tvly-ok")]);
        let resp = search_with_endpoints(
            &ctx,
            "general query",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Auto,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "tavily");
        let statuses = search_provider_statuses(&state_dir).unwrap();
        assert!(statuses["brave"].cooldown_remaining_secs > 80_000);
        assert_eq!(statuses["brave"].last_error_status, Some(401));

        let reqs_before = brave_reqs.lock().unwrap().len();
        // Same key -> Brave skipped without HTTP request
        let resp2 = search_with_endpoints(
            &ctx,
            "another query",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Auto,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp2.provider, "tavily");
        assert_eq!(brave_reqs.lock().unwrap().len(), reqs_before);

        // Rotate key -> fingerprint changes, cooldown ignored immediately!
        std::env::set_var("BRAVE_API_KEY", "key-good-rotated");
        let statuses_after = search_provider_statuses(&state_dir).unwrap();
        assert_eq!(statuses_after["brave"].cooldown_remaining_secs, 0);
        // Clear last_used burst timestamp via explicit override check: first wait or test explicit
        let resp3 = search_with_endpoints(
            &ctx,
            "rotated query",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Brave,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp3.provider, "brave");
        let statuses_cleared = search_provider_statuses(&state_dir).unwrap();
        assert_eq!(statuses_cleared["brave"].cooldown_remaining_secs, 0);
        assert_eq!(statuses_cleared["brave"].last_error_status, None);
    }

    // 3. Non-JSON HTML WAF 403 -> downgraded to 300s (not 86_400s)
    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-403-waf")]);
        let _ = search_with_endpoints(
            &ctx,
            "waf query",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Brave,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap_err();
        let statuses = search_provider_statuses(&state_dir).unwrap();
        let rem = statuses["brave"].cooldown_remaining_secs;
        assert!(
            (290..=301).contains(&rem),
            "expected ~300s WAF cooldown, got {rem}s"
        );
        clear_provider_cooldown(&state_dir, CredentialProvider::Brave).unwrap();
        let statuses2 = search_provider_statuses(&state_dir).unwrap();
        assert_eq!(statuses2["brave"].cooldown_remaining_secs, 0);
    }

    // 4. 400 does NOT poison provider cooldown
    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-400")]);
        let _ = search_with_endpoints(
            &ctx,
            "bad query",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Brave,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap_err();
        let statuses = search_provider_statuses(&state_dir).unwrap();
        assert_eq!(statuses["brave"].cooldown_remaining_secs, 0);
    }

    brave_srv.abort();
    tavily_srv.abort();
}

#[tokio::test]
async fn brave_burst_spillover_and_intent_routing() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"web":{"results":[{"title":"From Brave","url":"https://brave.example","description":"b"}]}}"#,
        )
    })
    .await;
    let (tavily_base, _, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"From Tavily","url":"https://tavily.example","content":"t"}]}"#,
        )
    })
    .await;
    let (serper_base, _, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"organic":[{"title":"From Serper","link":"https://serper.example","snippet":"s"}]}"#,
        )
    })
    .await;
    let (exa_base, _, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"From Exa","url":"https://exa.example","highlights":["e"]}]}"#,
        )
    })
    .await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        serper_url: format!("{serper_base}/search"),
        exa_url: format!("{exa_base}/search"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());

    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-key"),
        ("TAVILY_API_KEY", "t-key"),
        ("SERPER_API_KEY", "s-key"),
        ("EXA_API_KEY", "e-key"),
    ]);

    // 1. General query with --site alone does NOT force Exact -> picks Brave first
    let r1 = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Auto,
            site: Some("docs.rs".to_string()),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r1.provider, "brave");

    // 2. Deterministic Brave burst spillover boundary (1099ms demotes to Tavily; 1100ms stays Brave).
    let burst_dir_guard = TempStateDir::new();
    let burst_dir = burst_dir_guard.path().to_path_buf();
    let ordered = [
        pleb::search::ConcreteProvider::Brave,
        pleb::search::ConcreteProvider::Tavily,
    ];
    let mut fps = std::collections::BTreeMap::new();
    fps.insert(pleb::search::ConcreteProvider::Brave, "b-fp".to_string());
    fps.insert(pleb::search::ConcreteProvider::Tavily, "t-fp".to_string());
    let d1 = pleb::search::state::reserve_dispatch_with_seq_sync(
        &burst_dir,
        &ordered,
        &[],
        &fps,
        10_000,
        10_000,
    )
    .unwrap();
    assert!(matches!(
        d1,
        pleb::search::state::DispatchDecision::Selected {
            provider: pleb::search::ConcreteProvider::Brave,
            wait_ms: 0,
            ..
        }
    ));
    let d2 = pleb::search::state::reserve_dispatch_with_seq_sync(
        &burst_dir,
        &ordered,
        &[],
        &fps,
        10_000 + 1_099,
        10_000,
    )
    .unwrap();
    assert!(matches!(
        d2,
        pleb::search::state::DispatchDecision::Selected {
            provider: pleb::search::ConcreteProvider::Tavily,
            wait_ms: 0,
            ..
        }
    ));
    // 2b. A burst never spills onto a budget-conserved provider: Brave waits its slot instead.
    let conserve_dir_guard = TempStateDir::new();
    let conserve_dir = conserve_dir_guard.path().to_path_buf();
    let conserved = [pleb::search::ConcreteProvider::Tavily];
    pleb::search::state::reserve_dispatch_with_seq_sync(
        &conserve_dir,
        &ordered,
        &conserved,
        &fps,
        10_000,
        10_000,
    )
    .unwrap();
    let held = pleb::search::state::reserve_dispatch_with_seq_sync(
        &conserve_dir,
        &ordered,
        &conserved,
        &fps,
        10_000 + 1_000,
        10_000,
    )
    .unwrap();
    assert!(matches!(
        held,
        pleb::search::state::DispatchDecision::Selected {
            provider: pleb::search::ConcreteProvider::Brave,
            wait_ms: 100,
            ..
        }
    ));

    let d3 = pleb::search::state::reserve_dispatch_with_seq_sync(
        &burst_dir,
        &ordered,
        &[],
        &fps,
        10_000 + 1_100,
        10_000,
    )
    .unwrap();
    assert!(matches!(
        d3,
        pleb::search::state::DispatchDecision::Selected {
            provider: pleb::search::ConcreteProvider::Brave,
            wait_ms: 0,
            ..
        }
    ));

    // 3. Lexical needle query -> routes to Serper (Exact order: Searxng -> Serper -> ...)
    let r3 = search_with_endpoints(
        &ctx,
        "E0382 borrow of moved value",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Auto,
            // Intent order only: under `balanced`, Serper's one-time pool is conserved.
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r3.provider, "serper");

    // 4. Semantic mode -> routes to Exa
    let r4 = search_with_endpoints(
        &ctx,
        "local first collaborative software",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Auto,
            mode: SearchMode::Semantic,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r4.provider, "exa");

    // 5. --extra-snippets with clean state -> routes to Brave (even if SearXNG were configured)
    clear_search_state(&state_dir).unwrap();
    let r5 = search_with_endpoints(
        &ctx,
        "rust async streams",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Auto,
            extra_snippets: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r5.provider, "brave");

    brave_srv.abort();
    tavily_srv.abort();
    serper_srv.abort();
    exa_srv.abort();
}

#[tokio::test]
async fn federated_rrf_merging_partial_failure_tie_breaking_and_zero_key_degradation() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    // Brave (slot 0): shared at rank 1 (plus intra-provider dup at rank 2), brave-only at rank 3
    let (brave_base, brave_reqs, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "web": {
                "results": [
                  { "title": "Shared Guide", "url": "https://shared.example/guide/", "description": "Short", "extra_snippets": ["E1", "E2", "E3", "E4"] },
                  { "title": "Shared Dup", "url": "https://shared.example/guide?utm_source=brave", "description": "Dup" },
                  { "title": "Brave Unique", "url": "https://tie-b.example", "description": "Brave tie" }
                ]
              }
            }"#,
        )
    })
    .await;

    // Serper (slot 1): preferred alias at rank 1, shared at rank 2.
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, idx| {
        if idx == 1 {
            // Second test call simulates partial failure (HTTP 500)
            return MockHttpResponse::json(500, r#"{"error":"upstream"}"#);
        }
        MockHttpResponse::json(
            200,
            r#"{
              "organic": [
                { "title": "Protocol migration guide | Docs", "link": "https://tie-s.example", "snippet": "Migrate storage clients by updating the connection profile and restarting each reader individually." },
                { "title": "Shared Guide", "link": "https://shared.example/guide", "snippet": "Much richer and longer primary snippet from Serper", "sitelinks": [
                  { "title": "S1", "snippet": "Extra 5" },
                  { "title": "S2", "snippet": "Extra 6 should be capped" }
                ]}
              ]
            }"#,
        )
    })
    .await;

    // Exa (slot 2): alternate URL for the Serper rank-1 result.
    let (exa_base, exa_reqs, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "results": [
                { "title": "Protocol migration guide - Archive", "url": "https://tie-e.example", "highlights": ["Migrate storage clients by updating the connection profile and restarting each reader individually."] }
              ]
            }"#,
        )
    })
    .await;

    let (ddg_base, _, ddg_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::html(200, DDG_FIXTURE)).await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        serper_url: format!("{serper_base}/search"),
        exa_url: format!("{exa_base}/search"),
        ddg_url: format!("{ddg_base}/html/"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());

    // 1. Full 3-provider federated merge with limit=3 (sub-provider limit must be 10)
    {
        let _env = EnvGuard::new(&[
            ("BRAVE_API_KEY", "b-key"),
            ("SERPER_API_KEY", "s-key"),
            ("EXA_API_KEY", "e-key"),
        ]);

        let resp = search_with_endpoints(
            &ctx,
            "rust reqwest",
            &SearchOptions {
                limit: SearchLimit::new(3).unwrap(),
                provider: SearchProvider::Federated,
                extra_snippets: true,
                budget: Some(pleb::search::BudgetPolicy::Ignore),
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();

        assert_eq!(resp.provider, "federated");
        assert_eq!(resp.providers_used, vec!["brave", "serper", "exa"]);
        assert_eq!(resp.results.len(), 3);

        // Shared URL ranked #1 (present in Brave rank 1 + Serper rank 2)
        assert_eq!(resp.results[0].url, "https://shared.example/guide/");
        assert_eq!(
            resp.results[0].snippet,
            "Much richer and longer primary snippet from Serper"
        );
        // Capped at MAX_EXTRA_SNIPPETS = 5
        assert_eq!(resp.results[0].extra_snippets.len(), 5);

        // Tie at score 1/61 between Serper (slot 1, rank 1) and Exa (slot 2, rank 1):
        // Serper wins on first_provider_slot (1 < 2)!
        assert_eq!(resp.results[1].url, "https://tie-s.example");
        assert_eq!(resp.results[1].alternate_urls, ["https://tie-e.example"]);
        assert_eq!(resp.collapsed_duplicates, 1);
        // The Brave result backfills the slot vacated by the Exa alias.
        assert_eq!(resp.results[2].url, "https://tie-b.example");

        // Sub-provider limit was limit.max(10).min(20) == 10
        assert!(brave_reqs.lock().unwrap()[0].target.contains("count=10"));
        let sbody: serde_json::Value =
            serde_json::from_str(&serper_reqs.lock().unwrap()[0].body).unwrap();
        assert_eq!(sbody["num"], 10);
        let ebody: serde_json::Value =
            serde_json::from_str(&exa_reqs.lock().unwrap()[0].body).unwrap();
        assert_eq!(ebody["numResults"], 10);

        // 2. Partial failure: Serper returns 500, Brave + Exa succeed!
        clear_search_state(&state_dir).unwrap();
        let resp2 = search_with_endpoints(
            &ctx,
            "rust reqwest",
            &SearchOptions {
                limit: SearchLimit::new(5).unwrap(),
                provider: SearchProvider::Federated,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp2.provider, "federated");
        assert_eq!(resp2.providers_used, vec!["brave", "exa"]);
        let statuses = search_provider_statuses(&state_dir).unwrap();
        assert!(statuses["serper"].cooldown_remaining_secs > 0);
        assert_eq!(statuses["serper"].last_error_status, Some(500));
    }

    // 3. Zero credentials -> degrades cleanly to [DuckDuckGo]
    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[]);
        let resp = search_with_endpoints(
            &ctx,
            "rust",
            &SearchOptions {
                limit: SearchLimit::new(5).unwrap(),
                provider: SearchProvider::Federated,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "federated");
        assert_eq!(resp.providers_used, vec!["duckduckgo"]);
        assert_eq!(resp.results.len(), 2);
    }

    brave_srv.abort();
    serper_srv.abort();
    exa_srv.abort();
    ddg_srv.abort();
}

#[test]
fn deduplicate_search_results_collapses_url_aliases_and_cross_posts_without_false_positives() {
    let input = vec![
        SearchResult {
            title: "PostgreSQL and MySQL compatibility matrix | SurrealDB Docs".to_string(),
            url: "https://surrealdb.com/docs/reference/protocols/sql-compatibility".to_string(),
            snippet: "The PostgreSQL dialect accepts the column type, the distance operators and the hnsw indexes of the pgvector extension.".to_string(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
        // Same-host alias URL with identical title core and snippet
        SearchResult {
            title: "PostgreSQL and MySQL compatibility matrix | REST API | Database".to_string(),
            url: "https://surrealdb.com/docs/reference/rest-api/sql-compatibility".to_string(),
            snippet: "The PostgreSQL dialect accepts the column type, the distance operators and the hnsw indexes of the pgvector extension.".to_string(),
            published_date: Some("2025-04-10".to_string()),
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
        // Tracking-param duplicate of #1 -> collapsed without adding to alternate_urls
        SearchResult {
            title: "PostgreSQL and MySQL compatibility matrix".to_string(),
            url: "https://surrealdb.com/docs/reference/protocols/sql-compatibility?utm_source=test".to_string(),
            snippet: "Short".to_string(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
        // Cross-post pair: slightly modified title, verbatim shared prose >= 96 chars
        SearchResult {
            title: "How to use Surrealism to build your own SurrealDB extensions | SurrealDB".to_string(),
            url: "https://surrealdb.com/blog/how-to-use-surrealism".to_string(),
            snippet: "Being able to add functions just like that means that new functionality can be added today to your existing SurrealDB version with two DEFINE statements.".to_string(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
        SearchResult {
            title: "How to use Surrealism to build your own custom SurrealDB extensions - DEV Community".to_string(),
            url: "https://dev.to/surrealdb/how-to-use-surrealism-1dj8".to_string(),
            snippet: "Being able to add functions just like that means that new functionality can be added today to your existing SurrealDB version with two DEFINE statements.".to_string(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
        // Distinct page on same site must NOT be collapsed
        SearchResult {
            title: "Postgres wire protocol | SurrealDB Docs".to_string(),
            url: "https://surrealdb.com/docs/reference/protocols/postgres-protocol".to_string(),
            snippet: "Connect with standard Postgres clients and drivers over wire protocol v3.".to_string(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
    ];

    let (deduped, collapsed) = deduplicate_search_results(input, 8, false);
    assert_eq!(collapsed, 3);
    assert_eq!(deduped.len(), 3);
    assert_eq!(
        deduped[0].url,
        "https://surrealdb.com/docs/reference/protocols/sql-compatibility"
    );
    assert_eq!(
        deduped[0].alternate_urls,
        vec!["https://surrealdb.com/docs/reference/rest-api/sql-compatibility"]
    );
    assert_eq!(
        deduped[1].url,
        "https://surrealdb.com/blog/how-to-use-surrealism"
    );
    assert_eq!(
        deduped[1].alternate_urls,
        vec!["https://dev.to/surrealdb/how-to-use-surrealism-1dj8"]
    );
    assert_eq!(
        deduped[2].url,
        "https://surrealdb.com/docs/reference/protocols/postgres-protocol"
    );
    assert!(deduped[2].alternate_urls.is_empty());
}

#[test]
fn search_deduplication_preserves_reference_siblings_and_primary_evidence() {
    let result = |path: &str, title: &str, snippet: String, extra: &str| SearchResult {
        title: title.into(),
        url: format!("https://docs.example/{path}"),
        snippet,
        published_date: None,
        extra_snippets: vec![extra.into()],
        alternate_urls: vec![],
    };

    let boilerplate = "Use this reference for the current API guide ";
    assert_eq!(boilerplate.len(), 45);
    let list = result(
        "list",
        "API Reference - List Pets - Acme",
        format!("{boilerplate}List the pets in the current account."),
        "Primary excerpt",
    );
    let delete = result(
        "delete",
        "API Reference - Delete Pet - Acme",
        format!("{boilerplate}Delete a pet by its identifier."),
        "Delete excerpt",
    );
    let (siblings, collapsed) = deduplicate_search_results(vec![list.clone(), delete], 2, true);
    assert_eq!(siblings.len(), 2);
    assert_eq!(collapsed, 0);

    // Identical text still leaves distinct title cores when separators are mixed.
    let sibling = result(
        "create",
        "API Reference | Create Pet - Acme",
        list.snippet.clone(),
        "Create excerpt",
    );
    let (siblings, collapsed) = deduplicate_search_results(vec![list.clone(), sibling], 2, true);
    assert_eq!(siblings.len(), 2);
    assert_eq!(collapsed, 0);

    // A 45-character boilerplate prefix alone cannot merge results with identical titles.
    let short_overlap = result(
        "older",
        &list.title,
        format!("{boilerplate}Review changes before upgrading."),
        "Previous edition",
    );
    let (_, collapsed) = deduplicate_search_results(vec![list.clone(), short_overlap], 2, true);
    assert_eq!(collapsed, 0);

    let alias = result(
        "list-pets",
        "API Reference - List Pets | Archive",
        format!("{} Use the page token to continue.", list.snippet),
        "Alias excerpt",
    );
    let alias_url = alias.url.clone();
    let (retained, collapsed) = deduplicate_search_results(vec![list.clone(), alias], 2, true);
    assert_eq!(collapsed, 1);
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].url, list.url);
    assert_eq!(retained[0].snippet, list.snippet);
    assert_eq!(retained[0].extra_snippets, list.extra_snippets);
    assert_eq!(retained[0].alternate_urls, [alias_url]);
}

#[tokio::test]
async fn search_refuses_cross_origin_redirect_before_sending_brave_key() {
    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "redirect-test-key")]);
    let (destination, destination_requests, destination_server) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, "{}")).await;
    let (origin, origin_requests, origin_server) = spawn_mock_server(move |_, _| {
        MockHttpResponse::json(302, "").with_header("Location", format!("{destination}/redirected"))
    })
    .await;

    let dir = TempStateDir::new();
    let err = search_with_endpoints(
        &test_ctx(dir.path().to_path_buf()),
        "rust",
        &SearchOptions {
            provider: SearchProvider::Brave,
            ..SearchOptions::default()
        },
        &ProviderEndpoints {
            brave_url: format!("{origin}/web/search"),
            ..ProviderEndpoints::default()
        },
    )
    .await
    .unwrap_err();

    origin_server.abort();
    destination_server.abort();
    let origin_requests = origin_requests.lock().unwrap();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(
        origin_requests[0].headers["x-subscription-token"],
        "redirect-test-key"
    );
    assert!(destination_requests.lock().unwrap().is_empty());
    let message = err.to_string();
    assert!(
        message.contains("redirect refused because the origin changed"),
        "{message}"
    );
    assert!(!message.contains("redirect-test-key"));
}

#[tokio::test]
async fn search_follows_same_origin_redirect_with_brave_key() {
    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "redirect-test-key")]);
    let (origin, requests, server) = spawn_mock_server(|_, request_index| {
        if request_index == 0 {
            MockHttpResponse::json(302, "").with_header("Location", "/redirected")
        } else {
            MockHttpResponse::json(
                200,
                r#"{"web":{"results":[{"title":"Rust","url":"https://example.com/rust","description":"Rust documentation"}]}}"#,
            )
        }
    })
    .await;

    let dir = TempStateDir::new();
    let response = search_with_endpoints(
        &test_ctx(dir.path().to_path_buf()),
        "rust",
        &SearchOptions {
            provider: SearchProvider::Brave,
            ..SearchOptions::default()
        },
        &ProviderEndpoints {
            brave_url: format!("{origin}/web/search"),
            ..ProviderEndpoints::default()
        },
    )
    .await
    .unwrap();

    server.abort();
    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].url, "https://example.com/rust");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].target, "/redirected");
    for request in requests.iter() {
        assert_eq!(request.headers["x-subscription-token"], "redirect-test-key");
    }
}

#[tokio::test]
async fn search_rejects_oversized_plain_and_gzip_provider_responses() {
    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "oversize-test-key")]);
    const LIMIT: usize = 4 * 1024 * 1024;
    let mut body = String::from(r#"{"web":{"results":[]},"padding":""#);
    body.push_str(&"a".repeat(LIMIT));
    body.push_str(r#""}"#);
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(body.as_bytes()).unwrap();
    let compressed_body = encoder.finish().unwrap();
    assert!(compressed_body.len() < LIMIT);

    let mut compressed = MockHttpResponse::json(200, "").with_header("Content-Encoding", "gzip");
    compressed.body = compressed_body;
    for mock in [MockHttpResponse::json(200, body), compressed] {
        let (origin, _, server) = spawn_mock_server(move |_, _| mock.clone()).await;
        let dir = TempStateDir::new();
        let err = search_with_endpoints(
            &test_ctx(dir.path().to_path_buf()),
            "rust",
            &SearchOptions {
                provider: SearchProvider::Brave,
                ..SearchOptions::default()
            },
            &ProviderEndpoints {
                brave_url: format!("{origin}/web/search"),
                ..ProviderEndpoints::default()
            },
        )
        .await
        .unwrap_err();

        server.abort();
        assert_eq!(
            err.to_string(),
            format!("brave search response exceeded {LIMIT} byte limit")
        );
        let statuses = search_provider_statuses(dir.path()).unwrap();
        assert_eq!(statuses["brave"].last_error_status, Some(200));
    }
}

#[tokio::test]
async fn localhost_search_preserves_error_status_with_oversized_content_length_and_caps_ddg() {
    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "oversize-test-key")]);
    const LIMIT: usize = 4 * 1024 * 1024;
    let (origin, _, server) = spawn_mock_server(|request, _| {
        let large_body = "a".repeat(LIMIT + 1);
        if request.target.starts_with("/rate?") {
            MockHttpResponse::json(429, large_body).with_header("Retry-After", "45")
        } else if request.target.starts_with("/auth?") {
            MockHttpResponse::json(401, large_body)
        } else if request.target.starts_with("/blocked?") {
            MockHttpResponse::html(403, large_body)
        } else {
            MockHttpResponse::html(200, large_body)
        }
    })
    .await;
    for (path, provider, message, cooldown) in [
        (
            "/rate",
            SearchProvider::Brave,
            "rate-limited (HTTP 429)",
            45,
        ),
        (
            "/auth",
            SearchProvider::Brave,
            "authentication/quota failed (HTTP 401)",
            86_400,
        ),
        (
            "/blocked",
            SearchProvider::Brave,
            "blocked by WAF (HTTP 403)",
            300,
        ),
        (
            "/ddg",
            SearchProvider::DuckDuckGo,
            "response body exceeded 4194304 byte limit",
            60,
        ),
    ] {
        let dir = TempStateDir::new();
        let result = search_with_endpoints(
            &test_ctx(dir.path().to_path_buf()),
            "rust",
            &SearchOptions {
                provider,
                ..SearchOptions::default()
            },
            &ProviderEndpoints {
                brave_url: format!("{origin}{path}"),
                ddg_url: format!("{origin}{path}"),
                ..ProviderEndpoints::default()
            },
        )
        .await
        .unwrap_err();
        assert!(result.to_string().contains(message), "{result}");
        if provider == SearchProvider::Brave {
            let statuses = search_provider_statuses(dir.path()).unwrap();
            assert!((cooldown - 5..=cooldown).contains(&statuses["brave"].cooldown_remaining_secs));
        } else {
            let summary = provider_health_summary(dir.path()).unwrap();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let remaining = summary["duckduckgo"]
                .cooldown_until_epoch_secs
                .saturating_sub(now);
            assert!((cooldown - 5..=cooldown).contains(&remaining));
        }
    }
    server.abort();
}

#[tokio::test]
async fn brave_search_suppresses_unrequested_extra_snippets_and_tracks_fallback_and_dedup() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
              "web": {
                "results": [
                  {
                    "title": "Compatibility matrix | Docs",
                    "url": "https://docs.example/protocols/compat",
                    "description": "Feature-by-feature compatibility matrix covering queries, writes, DDL, and transactions.",
                    "extra_snippets": ["Unrequested excerpt one", "Unrequested excerpt two"]
                  },
                  {
                    "title": "Compatibility matrix | REST",
                    "url": "https://docs.example/rest/compat",
                    "description": "Feature-by-feature compatibility matrix covering queries, writes, DDL, and transactions.",
                    "extra_snippets": ["Duplicate excerpt"]
                  }
                ]
              }
            }"#,
        )
    })
    .await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "b-key")]);

    let compact = search_with_endpoints(
        &ctx,
        "compat matrix",
        &SearchOptions {
            limit: SearchLimit::new(6).unwrap(),
            provider: SearchProvider::Brave,
            extra_snippets: false,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(compact.results.len(), 1);
    assert_eq!(compact.collapsed_duplicates, 1);
    assert!(compact.results[0].extra_snippets.is_empty());
    assert_eq!(
        compact.results[0].alternate_urls,
        vec!["https://docs.example/rest/compat"]
    );

    let expanded = search_with_endpoints(
        &ctx,
        "compat matrix",
        &SearchOptions {
            limit: SearchLimit::new(6).unwrap(),
            provider: SearchProvider::Brave,
            extra_snippets: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(expanded.results.len(), 1);
    assert_eq!(
        expanded.results[0].extra_snippets,
        vec!["Unrequested excerpt one", "Unrequested excerpt two"]
    );

    brave_srv.abort();
}

#[test]
fn search_providers_extract_and_normalize_published_dates() {
    let brave_json = r#"{
        "web": {
            "results": [
                {"title": "ISO Result", "url": "https://example.com/a", "description": "desc", "page_age": "2024-05-22T14:30:00", "age": "May 22, 2024"},
                {"title": "Relative Fallback", "url": "https://example.com/b", "description": "desc", "age": "3 days ago"}
            ]
        }
    }"#;
    let brave = parse_brave_json(brave_json, 5, false).unwrap();
    assert_eq!(brave[0].published_date.as_deref(), Some("2024-05-22"));
    assert_eq!(brave[1].published_date.as_deref(), Some("3 days ago"));

    let tavily_json = r#"{
        "results": [
            {"title": "Tavily Hit", "url": "https://example.com/t", "content": "text", "published_date": "2026-06-12T00:00:00Z"}
        ]
    }"#;
    let tavily = parse_tavily_json(tavily_json, 5, false).unwrap();
    assert_eq!(tavily[0].published_date.as_deref(), Some("2026-06-12"));

    // Dedup merges ISO published_date onto alias winner that lacked one
    let (deduped, _) = deduplicate_search_results(
        vec![
            SearchResult {
                title: "Same Story | Site A".into(),
                url: "https://a.example/story".into(),
                snippet: "A long verbatim shared summary sentence that ensures the deduplicator merges these two aliases cleanly together.".into(),
                published_date: Some("2 days ago".into()),
                extra_snippets: vec![],
                alternate_urls: vec![],
            },
            SearchResult {
                title: "Same Story | Site B".into(),
                url: "https://b.example/story".into(),
                snippet: "A long verbatim shared summary sentence that ensures the deduplicator merges these two aliases cleanly together.".into(),
                published_date: Some("2026-12-01".into()),
                extra_snippets: vec![],
                alternate_urls: vec![],
            },
        ],
        5,
        false,
    );
    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].published_date.as_deref(), Some("2026-12-01"));
}

#[test]
fn offline_search_deduplicates_markdown_index_only() {
    let results = [
        "foo/",
        "foo/index.md#intro",
        "foo/guide.md",
        "foo/myindex.md",
        "foo/index.md?v=2",
    ]
    .map(|path| SearchResult {
        title: path.to_owned(),
        url: format!("https://example.org/{path}"),
        snippet: String::new(),
        published_date: None,
        extra_snippets: vec![],
        alternate_urls: vec![],
    });
    let (kept, collapsed) = deduplicate_search_results(results.into(), 10, false);
    assert_eq!(collapsed, 1);
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[0].url, "https://example.org/foo/");
}

/// A usage endpoint that never answers is not asked again at once, delays only the search that
/// asked it, and does not discard the snapshot another endpoint returned.
#[tokio::test]
async fn slow_usage_endpoint_is_recorded_and_not_asked_on_every_search() {
    use pleb::search::UsageEndpoints;
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();
    let (searxng_base, _, searxng_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Hit","url":"https://hit.example","content":"c"}]}"#,
        )
    })
    .await;
    let (firecrawl_base, firecrawl_reqs, firecrawl_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"success":true,"data":{"remainingCredits":990,"planCredits":1000}}"#,
        )
    })
    .await;
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asked_srv = Arc::clone(&asked);
    let silent_srv = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = silent.accept().await {
            asked_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            held.push(sock);
        }
    });

    let endpoints = ProviderEndpoints {
        usage: Some(UsageEndpoints {
            tavily_url: format!("http://{silent_addr}/usage"),
            firecrawl_url: format!("{firecrawl_base}/usage"),
        }),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[
        ("TAVILY_API_KEY", "t-key"),
        ("FIRECRAWL_API_KEY", "f-key"),
        ("SEARXNG_URL", searxng_base.as_str()),
    ]);

    for (round, query) in ["first", "second", "third"].into_iter().enumerate() {
        let start = std::time::Instant::now();
        search_with_endpoints(
            &ctx,
            query,
            &SearchOptions {
                provider: SearchProvider::Searxng,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
        if round > 0 {
            assert!(
                start.elapsed() < Duration::from_millis(700),
                "search {round} waited for the usage endpoint: {:?}",
                start.elapsed()
            );
        }
    }
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(firecrawl_reqs.lock().unwrap().len(), 1);
    let statuses = search_provider_statuses(&state_dir).unwrap();
    let firecrawl = statuses["firecrawl"].budget.as_ref().unwrap();
    assert_eq!(firecrawl.remaining, Some(990));

    // The same holds after a key change that no search has used yet.
    std::fs::write(
        state_dir.join("search-state.json"),
        r#"{"tavily":{"month_key":"","month_requests":0,"cooldown_until_epoch_secs":0,"last_used_epoch_ms":0,"key_fingerprint":"previous"}}"#,
    )
    .unwrap();
    for query in ["fourth", "fifth", "sixth"] {
        search_with_endpoints(
            &ctx,
            query,
            &SearchOptions {
                provider: SearchProvider::Searxng,
                ..SearchOptions::default()
            },
            &endpoints,
        )
        .await
        .unwrap();
    }
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);

    // An endpoint that cannot be reached counts as one that gave no answer.
    silent_srv.abort();
    let _ = silent_srv.await;
    std::fs::remove_file(state_dir.join("search-state.json")).unwrap();
    search_with_endpoints(
        &ctx,
        "seventh",
        &SearchOptions {
            provider: SearchProvider::Searxng,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state_dir.join("search-state.json")).unwrap())
            .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let wait = |provider: &str| {
        let schedule = state[provider]["budget_refresh_after"].as_object().unwrap();
        schedule.values().next().unwrap().as_u64().unwrap() - now
    };
    assert!(wait("tavily") <= 300, "{state}");
    assert!(wait("firecrawl") > 3_000, "{state}");

    searxng_srv.abort();
    firecrawl_srv.abort();
}

/// docs/34: Firecrawl request mapping, Brave header budgets, usage-endpoint refresh, and
/// credit-aware routing under `balanced` and `free-only`.
#[tokio::test]
async fn credit_budgets_route_around_exhausted_and_unknown_providers() {
    use pleb::search::{
        declare_user_budget, AllowancePeriod, BudgetDeclaration, BudgetPolicy, BudgetStanding,
        UsageEndpoints,
    };
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let (firecrawl_base, firecrawl_reqs, firecrawl_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"success":true,"data":{"web":[{"url":"https://docs.rs/tokio/a","title":"From Firecrawl","description":"f"}]}}"#,
        )
    })
    .await;
    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"web":{"results":[{"title":"From Brave","url":"https://brave.example","description":"b"}]}}"#,
        )
        .with_header("X-RateLimit-Limit", "1, 2000")
        .with_header("X-RateLimit-Remaining", "1, 0")
        .with_header("X-RateLimit-Reset", "1, 86400")
    })
    .await;
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"organic":[{"title":"From Serper","link":"https://serper.example","snippet":"s"}]}"#,
        )
    })
    .await;
    let (tavily_base, tavily_reqs, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"From Tavily","url":"https://tavily.example","content":"t"}]}"#,
        )
    })
    .await;
    let (tavily_usage_base, tavily_usage_reqs, tavily_usage_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"key":{"usage":1000,"limit":null},"account":{"current_plan":"Researcher","plan_usage":1000,"plan_limit":1000}}"#,
        )
    })
    .await;
    let period_start = pleb::search::state::format_rfc3339_utc(now - 86_400);
    let period_end = pleb::search::state::format_rfc3339_utc(now + 29 * 86_400);
    let firecrawl_usage_body = format!(
        r#"{{"success":true,"data":{{"remainingCredits":990,"planCredits":1000,"billingPeriodStart":"{period_start}","billingPeriodEnd":"{period_end}"}}}}"#
    );
    let (firecrawl_usage_base, firecrawl_usage_reqs, firecrawl_usage_srv) =
        spawn_mock_server(move |_, _| MockHttpResponse::json(200, firecrawl_usage_body.clone()))
            .await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        serper_url: format!("{serper_base}/search"),
        firecrawl_url: format!("{firecrawl_base}/v2/search"),
        usage: Some(UsageEndpoints {
            tavily_url: format!("{tavily_usage_base}/usage"),
            firecrawl_url: format!("{firecrawl_usage_base}/v2/team/credit-usage"),
        }),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-key"),
        ("TAVILY_API_KEY", "t-key"),
        ("FIRECRAWL_API_KEY", "f-key"),
    ]);

    // 1. Explicit Firecrawl maps freshness, site, limit, and skips scraping.
    let r = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            limit: SearchLimit::new(5).unwrap(),
            provider: SearchProvider::Firecrawl,
            freshness: Some(Freshness::Week),
            site: Some("docs.rs".to_string()),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r.provider, "firecrawl");
    assert_eq!(r.results[0].url, "https://docs.rs/tokio/a");
    let req = firecrawl_reqs.lock().unwrap()[0].clone();
    assert_eq!(req.method, "POST");
    assert_eq!(req.target, "/v2/search");
    assert_eq!(
        req.headers.get("authorization").map(String::as_str),
        Some("Bearer f-key")
    );
    let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(body["query"], "site:docs.rs tokio runtime");
    assert_eq!(body["limit"], 5);
    assert_eq!(body["sources"][0]["type"], "web");
    assert_eq!(body["sources"][0]["tbs"], "qdr:w");
    assert_eq!(body["enrichment"], false);
    assert!(body.get("scrapeOptions").is_none());

    // 2. Brave's monthly rate-limit headers become a budget snapshot (0 left: exhausted).
    search_with_endpoints(
        &ctx,
        "anything",
        &SearchOptions {
            provider: SearchProvider::Brave,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    let statuses = search_provider_statuses(&state_dir).unwrap();
    let brave_budget = statuses["brave"].budget.clone().unwrap();
    assert_eq!(brave_budget.standing, BudgetStanding::Exhausted);
    assert_eq!(
        (brave_budget.remaining, brave_budget.limit),
        (Some(0), Some(2000))
    );

    // Explicit searches refreshed the usage endpoints once; the TTL holds further refreshes.
    assert_eq!(tavily_usage_reqs.lock().unwrap().len(), 1);
    assert_eq!(firecrawl_usage_reqs.lock().unwrap().len(), 1);
    assert_eq!(
        tavily_usage_reqs.lock().unwrap()[0]
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("Bearer t-key")
    );
    let statuses = search_provider_statuses(&state_dir).unwrap();
    assert_eq!(
        statuses["tavily"].budget.as_ref().unwrap().standing,
        BudgetStanding::Exhausted
    );
    let firecrawl_budget = statuses["firecrawl"].budget.clone().unwrap();
    assert_eq!(firecrawl_budget.standing, BudgetStanding::OnPace);
    // 990 reported, minus nothing: the explicit search happened before the refresh landed.
    assert!(firecrawl_budget.remaining.unwrap() <= 990);

    // 3. Balanced auto skips exhausted Brave (general order) and Tavily (semantic order).
    let general = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions::default(),
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(general.provider, "firecrawl");
    assert!(general
        .fallback_from
        .contains(&FallbackEntry::new("brave", FallbackReason::Exhausted)));
    let semantic = search_with_endpoints(
        &ctx,
        "papers about retrieval augmented agents",
        &SearchOptions {
            mode: SearchMode::Semantic,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(semantic.provider, "firecrawl");
    assert!(semantic
        .fallback_from
        .contains(&FallbackEntry::new("tavily", FallbackReason::Exhausted)));
    assert!(tavily_reqs.lock().unwrap().is_empty());
    assert_eq!(tavily_usage_reqs.lock().unwrap().len(), 1);

    // 4. Serper's free credits are a one-time pool of unknown size: balanced tries it after
    //    providers with headroom, free-only refuses it.
    std::env::set_var("SERPER_API_KEY", "s-key");
    let free_only = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions {
            budget: Some(BudgetPolicy::FreeOnly),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(free_only.provider, "firecrawl");
    assert!(free_only
        .fallback_from
        .contains(&FallbackEntry::new("serper", FallbackReason::Exhausted)));
    assert!(serper_reqs.lock().unwrap().is_empty());

    // A saved policy applies when a search passes none (MCP `pleb_search`).
    pleb::search::set_saved_policy(&state_dir, BudgetPolicy::FreeOnly).unwrap();
    let saved = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions::default(),
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(saved.provider, "firecrawl");
    assert!(saved
        .fallback_from
        .contains(&FallbackEntry::new("serper", FallbackReason::Exhausted)));
    pleb::search::set_saved_policy(&state_dir, BudgetPolicy::Balanced).unwrap();

    // 5. A one-time Serper pool of 1 credit is conserved, then exhausted after one search.
    declare_user_budget(
        &state_dir,
        "serper",
        BudgetDeclaration::Allowance {
            credits: 1,
            period: AllowancePeriod::Once,
        },
    )
    .unwrap();
    let pinned = search_with_endpoints(
        &ctx,
        "anything",
        &SearchOptions {
            provider: SearchProvider::Serper,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(pinned.provider, "serper");
    let statuses = search_provider_statuses(&state_dir).unwrap();
    assert_eq!(
        statuses["serper"].budget.as_ref().unwrap().standing,
        BudgetStanding::Exhausted
    );
    let after = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions::default(),
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(after.provider, "firecrawl");
    assert!(after
        .fallback_from
        .contains(&FallbackEntry::new("serper", FallbackReason::Exhausted)));
    assert_eq!(serper_reqs.lock().unwrap().len(), 1);

    // 6. Isolate budget policy from Brave's burst window. Age only its last
    // reservation in this private fixture, keeping the exhausted budget.
    let path = state_dir.join("search-state.json");
    let mut health: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let last = &mut health["brave"]["last_used_epoch_ms"];
    *last = last.as_u64().unwrap().checked_sub(60_000).unwrap().into();
    std::fs::write(path, serde_json::to_vec(&health).unwrap()).unwrap();
    let statuses = search_provider_statuses(&state_dir).unwrap();
    assert_eq!(
        statuses["brave"].budget.as_ref().unwrap().standing,
        BudgetStanding::Exhausted
    );
    let ignored = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions {
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(ignored.provider, "brave");

    for srv in [
        firecrawl_srv,
        brave_srv,
        serper_srv,
        tavily_srv,
        tavily_usage_srv,
        firecrawl_usage_srv,
    ] {
        srv.abort();
    }
}

#[tokio::test]
async fn searxng_filters_the_returned_page_before_counting_and_preserves_routing() {
    let _lock = ENV_LOCK.lock().await;
    let state = TempStateDir::new();
    let (base, requests, server) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[
            {"title":"Mirror","url":"https://docs.example/api-copy/foo","content":"a"},
            {"title":"Reference","url":"https://docs.example/api/foo","content":"b"},
            {"title":"Second","url":"https://docs.example/api/bar","content":"c"}
        ]}"#,
        )
    })
    .await;
    let (paid, paid_calls, paid_server) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, r#"{"organic":[]}"#)).await;
    let _env = EnvGuard::new(&[("SEARXNG_URL", &base), ("SERPER_API_KEY", "s-key")]);
    let ctx = test_ctx(state.path().to_path_buf());
    let endpoints = ProviderEndpoints {
        serper_url: format!("{paid}/search"),
        ddg_url: format!("{paid}/html/"),
        ..Default::default()
    };
    let mut options = SearchOptions {
        limit: SearchLimit::new(1).unwrap(),
        provider: SearchProvider::Searxng,
        ..Default::default()
    };
    for (q, site, title) in [
        ("foo", None, "Mirror"),
        ("site:docs.example/api foo", None, "Reference"),
        ("foo", Some("docs.example/api"), "Reference"),
    ] {
        options.site = site.map(str::to_owned);
        let response = search_with_endpoints(&ctx, q, &options, &endpoints)
            .await
            .unwrap();
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].title, title);
    }
    options.provider = SearchProvider::Auto;
    options.site = Some("docs.example/absent".into());
    let empty = search_with_endpoints(&ctx, "\"foo\"", &options, &endpoints)
        .await
        .unwrap();
    assert!(empty.results.is_empty());
    assert_eq!(empty.provider, "searxng");
    assert_eq!(requests.lock().unwrap().len(), 4);
    assert!(paid_calls.lock().unwrap().is_empty());
    server.abort();
    paid_server.abort();
}

#[tokio::test]
async fn auto_continues_past_an_empty_free_provider_but_not_an_empty_metered_one() {
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();

    // SearXNG answers 200 with nothing, as an instance with blocked upstream engines does.
    let (searx_base, searx_reqs, searx_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, r#"{"results":[]}"#)).await;
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, n| match n {
        0 => MockHttpResponse::json(
            200,
            r#"{"organic":[{"title":"From Serper","link":"https://serper.example","snippet":"s"}]}"#,
        ),
        1 => MockHttpResponse::json(200, r#"{"organic":[]}"#),
        _ => MockHttpResponse::json(500, r#"{"message":"down"}"#),
    })
    .await;
    let (ddg_base, ddg_reqs, ddg_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::html(500, "down")).await;
    let endpoints = ProviderEndpoints {
        serper_url: format!("{serper_base}/search"),
        ddg_url: format!("{ddg_base}/html/"),
        ..ProviderEndpoints::default()
    };
    let _env = EnvGuard::new(&[("SEARXNG_URL", &searx_base), ("SERPER_API_KEY", "s-key")]);
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let options = SearchOptions {
        limit: SearchLimit::new(3).unwrap(),
        provider: SearchProvider::Auto,
        no_cache: true,
        ..SearchOptions::default()
    };

    // 1. The empty SearXNG answer sends auto on to Serper, and is reported.
    let resp = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(resp.provider, "serper");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(
        resp.fallback_from,
        vec![FallbackEntry::new("searxng", FallbackReason::Empty)]
    );

    // 2. An empty answer from a metered provider stands: no further spend, no DuckDuckGo.
    let resp = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(resp.provider, "serper");
    assert!(resp.results.is_empty());

    // 3. When everything after the empty answer fails, the empty answer is returned, not an
    //    error; the empty SearXNG answers set no cooldown (it was asked every time).
    let resp = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(resp.provider, "searxng");
    assert!(resp.results.is_empty());
    assert_eq!(
        resp.fallback_from,
        vec![
            FallbackEntry::new("serper", FallbackReason::Error),
            FallbackEntry::new("duckduckgo", FallbackReason::Error),
        ]
    );
    assert_eq!(searx_reqs.lock().unwrap().len(), 3);
    assert_eq!(serper_reqs.lock().unwrap().len(), 3);
    assert_eq!(ddg_reqs.lock().unwrap().len(), 1);

    searx_srv.abort();
    serper_srv.abort();
    ddg_srv.abort();
}

fn result_at(url: &str, title: &str, snippet: &str) -> SearchResult {
    SearchResult {
        title: title.to_string(),
        url: url.to_string(),
        snippet: snippet.to_string(),
        published_date: None,
        extra_snippets: vec![],
        alternate_urls: vec![],
    }
}

#[test]
fn site_constraint_matches_host_subdomains_and_path_prefix() {
    use pleb::policy::result_matches_site;
    assert!(result_matches_site(
        "https://docs.rs/tokio/latest",
        "docs.rs"
    ));
    assert!(result_matches_site("https://api.docs.rs/x", "docs.rs"));
    assert!(result_matches_site(
        "https://example.com/a",
        "www.example.com"
    ));
    assert!(!result_matches_site("https://notdocs.rs/tokio", "docs.rs"));
    assert!(!result_matches_site(
        "https://docs.rs.evil.example/x",
        "docs.rs"
    ));
    // A path limits results to that page or pages beneath it, on segment boundaries.
    assert!(result_matches_site(
        "https://docs.rs/tokio",
        "docs.rs/tokio"
    ));
    assert!(result_matches_site(
        "https://docs.rs/Tokio/latest/tokio/",
        "docs.rs/tokio/"
    ));
    assert!(!result_matches_site(
        "https://docs.rs/tokio-util/latest",
        "docs.rs/tokio"
    ));
    assert!(!result_matches_site(
        "https://docs.rs/serde",
        "docs.rs/tokio"
    ));
    // Unparseable URLs are kept rather than silently dropped.
    assert!(result_matches_site("not a url", "docs.rs"));
}

#[test]
fn dedup_keys_ignore_scheme_www_and_mobile_but_keep_hash_routes() {
    let snippet = "A snippet long enough to be considered but different per provider.";
    let (kept, collapsed) = deduplicate_search_results(
        vec![
            result_at(
                "https://en.wikipedia.org/wiki/Rust",
                "Rust - Wikipedia",
                snippet,
            ),
            result_at("https://en.m.wikipedia.org/wiki/Rust", "Rust", "other text"),
            result_at("http://www.example.com/page", "Example page", snippet),
            result_at("https://example.com/page", "Example", "other"),
            result_at("https://app.example.org/#/guide/a", "Guide A", "a"),
            result_at("https://app.example.org/#/guide/b", "Guide B", "b"),
        ],
        10,
        false,
    );
    let urls: Vec<&str> = kept.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            "https://en.wikipedia.org/wiki/Rust",
            "http://www.example.com/page",
            "https://app.example.org/#/guide/a",
            "https://app.example.org/#/guide/b",
        ]
    );
    assert_eq!(collapsed, 2);
}

#[test]
fn shared_boilerplate_snippets_merge_only_across_hosts() {
    let boilerplate = "Foo Forum is the community for Foo users to ask questions, share answers, and learn from each other about every part of Foo.";
    let (kept, _) = deduplicate_search_results(
        vec![
            result_at(
                "https://forum.foo.dev/t/configure-caching",
                "How to configure caching in Foo - Foo Forum",
                boilerplate,
            ),
            result_at(
                "https://forum.foo.dev/t/configure-logging",
                "How to configure logging in Foo - Foo Forum",
                boilerplate,
            ),
        ],
        10,
        false,
    );
    assert_eq!(kept.len(), 2, "distinct threads on one host stay distinct");

    let (kept, collapsed) = deduplicate_search_results(
        vec![
            result_at(
                "https://forum.foo.dev/t/configure-caching",
                "How to configure caching in Foo - Foo Forum",
                boilerplate,
            ),
            result_at(
                "https://mirror.example/foo/configure-caching",
                "How to configure caching in Foo (mirror)",
                boilerplate,
            ),
        ],
        10,
        false,
    );
    assert_eq!((kept.len(), collapsed), (1, 1), "a cross-post still merges");
}

/// A provider endpoint that accepts connections and never answers.
async fn spawn_hung_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn hung_providers_neither_exhaust_auto_nor_hold_back_federated() {
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let (hung_base, hung_srv) = spawn_hung_server().await;
    let (tavily_base, _, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"From Tavily","url":"https://tavily.example","content":"t"}]}"#,
        )
    })
    .await;
    let endpoints = ProviderEndpoints {
        serper_url: format!("{hung_base}/search"),
        tavily_url: format!("{tavily_base}/search"),
        ..ProviderEndpoints::default()
    };
    let _env = EnvGuard::new(&[("SERPER_API_KEY", "s-key"), ("TAVILY_API_KEY", "t-key")]);

    // 1. Federated answers within the grace window after Tavily instead of waiting for Serper,
    //    and reports Serper as dropped.
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let started = std::time::Instant::now();
    let resp = search_with_endpoints(
        &ctx,
        "rust async runtime",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Federated,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(resp.providers_used, vec!["tavily"]);
    assert_eq!(
        resp.fallback_from,
        vec![FallbackEntry::new("serper", FallbackReason::TimedOut)]
    );

    // 2. In auto, a hung first hop uses up a 1s --timeout; the rest are reported, not tried.
    let short = RuntimeContext::new(RuntimeConfig {
        state_dir: state_guard.path().to_path_buf(),
        timeout: Duration::from_secs(1),
        use_daemon: false,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let started = std::time::Instant::now();
    let err = search_with_endpoints(
        &short,
        "\"ECONNRESET\" undici",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Auto,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(err.contains("serper: failed ("), "{err}");
    assert!(err.contains("search timeout was used up"), "{err}");

    hung_srv.abort();
    tavily_srv.abort();
}

#[tokio::test]
async fn http_400_naming_exhausted_credits_benches_the_provider() {
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(400, r#"{"message":"Not enough credits","statusCode":400}"#)
    })
    .await;
    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"web":{"results":[{"title":"From Brave","url":"https://brave.example","description":"b"}]}}"#,
        )
    })
    .await;
    let endpoints = ProviderEndpoints {
        serper_url: format!("{serper_base}/search"),
        brave_url: format!("{brave_base}/web/search"),
        ..ProviderEndpoints::default()
    };
    let _env = EnvGuard::new(&[("SERPER_API_KEY", "s-key"), ("BRAVE_API_KEY", "b-key")]);
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let options = SearchOptions {
        limit: SearchLimit::new(3).unwrap(),
        provider: SearchProvider::Auto,
        budget: Some(pleb::search::BudgetPolicy::Ignore),
        ..SearchOptions::default()
    };

    // Exact queries try Serper first; its credit 400 falls through to Brave.
    let first = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(first.provider, "brave");
    let health = provider_health_summary(state_guard.path()).unwrap();
    assert_eq!(health["serper"].last_error_status, Some(402));
    assert!(health["serper"].cooldown_until_epoch_secs > 0);

    // The next exact query skips Serper instead of paying a round trip to it again.
    let second = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(second.provider, "brave");
    assert_eq!(serper_reqs.lock().unwrap().len(), 1);

    serper_srv.abort();
    brave_srv.abort();
}

#[tokio::test]
async fn wave1_remote_provider_results_strip_esc_osc_c1_controls_end_to_end() {
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let payload = serde_json::json!({
        "web": {
            "results": [
                {
                    "title": "\u{001b}[31mRust\u{001b}[0m \u{001b}]52;c;ZGF0YQ==\u{0007}Safety [31m\r\nSpoof",
                    "url": "https://docs.example.org/rust\u{001b}]8;;evil\u{0007}",
                    "description": "Body \u{001b}]52;c;ZGF0YQ==\u{0007}\u{009b}2Jwith \u{009d}0;spoof\u{009c}literal [31m text\u{0000}\u{007f}.",
                    "extra_snippets": [
                        "\u{001b}[32mExtra\u{001b}[0m snippet [31m\u{0007}",
                        "\u{001b}]0;only-osc\u{0007}"
                    ],
                    "page_age": "2026-05-01T00:00:00Z"
                }
            ]
        }
    })
    .to_string();
    let (brave_base, _, brave_srv) =
        spawn_mock_server(move |_, _| MockHttpResponse::json(200, &payload)).await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..ProviderEndpoints::default()
    };
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "b-key")]);
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let resp = search_with_endpoints(
        &ctx,
        "rust safety",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Brave,
            extra_snippets: true,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();

    assert_eq!(resp.results.len(), 1);
    let item = &resp.results[0];
    assert_eq!(item.title, "Rust Safety [31m Spoof");
    assert_eq!(item.url, "https://docs.example.org/rust");
    assert_eq!(item.snippet, "Body with literal [31m text.");
    assert_eq!(item.extra_snippets, vec!["Extra snippet [31m"]);
    assert_eq!(item.published_date.as_deref(), Some("2026-05-01"));

    let json = serde_json::to_string(&resp).unwrap();
    let rendered = pleb::search::format_results(&resp);
    let urls = pleb::search::format_urls_only(&resp);
    for surface in [&json, &rendered, &urls] {
        for forbidden in [
            "\x1b",
            "\x07",
            "\u{009b}",
            "\u{009d}",
            "\u{009c}",
            "\\u001b",
            "\\u009b",
            "\\u009d",
            "52;c;ZGF0YQ==",
            "spoof",
            "only-osc",
            "evil",
        ] {
            assert!(
                !surface.contains(forbidden),
                "search output leaked {forbidden:?}: {surface}"
            );
        }
    }
    assert!(rendered.contains("[31m"), "{rendered}");
    assert_eq!(urls, "https://docs.example.org/rust");

    brave_srv.abort();
}

#[tokio::test]
async fn search_cache_deduplicates_queries_honors_bypass_and_records_stats() {
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let payload = serde_json::json!({
        "web": {
            "results": [
                {
                    "title": "Tokio Docs",
                    "url": "https://tokio.rs/docs",
                    "description": "Async runtime documentation."
                }
            ]
        }
    })
    .to_string();
    let (brave_base, brave_reqs, brave_srv) =
        spawn_mock_server(move |_, _| MockHttpResponse::json(200, payload.clone())).await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "cache-test-key")]);
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..ProviderEndpoints::default()
    };
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let opts = SearchOptions {
        limit: SearchLimit::new(3).unwrap(),
        provider: SearchProvider::Brave,
        ..SearchOptions::default()
    };

    // 1. First query hits provider and populates search-cache/.
    let first = search_with_endpoints(&ctx, "tokio runtime", &opts, &endpoints)
        .await
        .unwrap();
    assert!(!first.cached);
    assert_eq!(first.provider, "brave");
    assert_eq!(brave_reqs.lock().unwrap().len(), 1);
    assert!(state_guard.path().join("search-cache").is_dir());

    // 2. Identical query within TTL serves from disk cache with zero provider calls.
    let second = search_with_endpoints(&ctx, "  tokio runtime  ", &opts, &endpoints)
        .await
        .unwrap();
    assert!(second.cached);
    assert_eq!(second.provider, "brave");
    assert_eq!(second.results, first.results);
    assert_eq!(brave_reqs.lock().unwrap().len(), 1);
    assert!(
        pleb::search::format_search_status_line(&second, 3).contains(" | Cached: true | "),
        "cached status line must advertise Cached: true"
    );

    // 3. Stats record 2 total queries (1 cached) and only 1 provider request.
    let report =
        pleb::stats::query_stats(state_guard.path(), &pleb::stats::StatsQuery::default()).unwrap();
    let search_stats = report.search.as_ref().expect("search stats");
    assert_eq!(search_stats.queries.total, 2);
    assert_eq!(search_stats.queries.cached, 1);
    assert_eq!(search_stats.total_provider_requests, 1);
    let storage = report.storage.as_ref().expect("storage footprint");
    assert_eq!(storage.search_cache_entries, 1);
    assert!(storage.search_cache_bytes > 0);

    // 4. --no-cache bypasses cache and hits provider again.
    let bypass_opts = SearchOptions {
        no_cache: true,
        ..opts.clone()
    };
    let third = search_with_endpoints(&ctx, "tokio runtime", &bypass_opts, &endpoints)
        .await
        .unwrap();
    assert!(!third.cached);
    assert_eq!(brave_reqs.lock().unwrap().len(), 2);

    // 5. PLEB_NO_SEARCH_CACHE=1 bypasses cache.
    {
        let _no_cache_env = EnvGuard::new(&[
            ("BRAVE_API_KEY", "cache-test-key"),
            ("PLEB_NO_SEARCH_CACHE", "1"),
        ]);
        let fourth = search_with_endpoints(&ctx, "tokio runtime", &opts, &endpoints)
            .await
            .unwrap();
        assert!(!fourth.cached);
        assert_eq!(brave_reqs.lock().unwrap().len(), 3);
    }

    // 6. clear_state_dir removes search-cache/.
    pleb::context::clear_state_dir(state_guard.path()).unwrap();
    assert!(!state_guard.path().join("search-cache").exists());

    brave_srv.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_search_http_pools_requests_and_blocks_cross_origin_redirects() {
    use pleb::daemon::{daemon_stop, run_daemon, DaemonRequest, PROTOCOL_VERSION};

    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    // Verify Debug formatting redacts search headers and query parameters.
    let debug_str = format!(
        "{:?}",
        DaemonRequest::SearchHttp {
            method: "GET".into(),
            url: "https://api.example.com/search?q=secret-query".into(),
            headers: vec![("X-Subscription-Token".into(), "super-secret-api-key".into())],
            body_bytes: 0,
            timeout_ms: 5_000,
            max_body_bytes: 1024,
            expected_protocol_version: Some(PROTOCOL_VERSION),
            expected_build_id: None,
        }
    );
    assert!(!debug_str.contains("super-secret-api-key"), "{debug_str}");
    assert!(!debug_str.contains("secret-query"), "{debug_str}");
    assert!(debug_str.contains("REDACTED"), "{debug_str}");

    // Spawn daemon in-process on state_dir.
    let daemon_dir = state_dir.clone();
    let daemon_handle =
        tokio::spawn(async move { run_daemon(daemon_dir, Duration::from_secs(30), false).await });
    for _ in 0..50 {
        if pleb::daemon::daemon_ping(&state_dir).await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ping = pleb::daemon::daemon_ping(&state_dir)
        .await
        .expect("daemon should be ready");
    assert_eq!(ping.protocol_version, PROTOCOL_VERSION);

    // Mock POST provider (Tavily) + cross-origin redirect trap (Serper).
    let tavily_payload = serde_json::json!({
        "results": [
            {
                "title": "Daemon Pooled Result",
                "url": "https://example.org/pooled",
                "content": "Returned over warm daemon HTTP pool."
            }
        ]
    })
    .to_string();
    let (tavily_base, tavily_reqs, tavily_srv) = spawn_mock_server(move |req, _| {
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer daemon-tavily-secret")
        );
        MockHttpResponse::json(200, tavily_payload.clone())
    })
    .await;

    let (evil_base, evil_reqs, evil_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, "{}".to_string())).await;
    let evil_target = format!("{evil_base}/steal");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_addr = listener.local_addr().unwrap();
    let redirect_srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut sock, _)) = listener.accept().await {
            let location = evil_target.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let _env = EnvGuard::new(&[
        ("TAVILY_API_KEY", "daemon-tavily-secret"),
        ("SERPER_API_KEY", "daemon-serper-secret"),
    ]);
    let endpoints = ProviderEndpoints {
        tavily_url: format!("{tavily_base}/search"),
        serper_url: format!("http://{redirect_addr}/search"),
        ..ProviderEndpoints::default()
    };
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.clone(),
        timeout: Duration::from_secs(5),
        use_daemon: true,
        no_web_bot_auth: true,
        daemon_executable: Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        ..Default::default()
    })
    .unwrap();

    // 1. POST search routes through daemon SearchHttp without initializing Cronet slots.
    let resp = search_with_endpoints(
        &ctx,
        "pooled query",
        &SearchOptions {
            limit: SearchLimit::new(2).unwrap(),
            provider: SearchProvider::Tavily,
            no_cache: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "tavily");
    assert_eq!(resp.results[0].title, "Daemon Pooled Result");
    assert_eq!(tavily_reqs.lock().unwrap().len(), 1);
    let post_ping = pleb::daemon::daemon_ping(&state_dir).await.unwrap();
    assert_eq!(
        post_ping.cronet_slots, 0,
        "SearchHttp must not spin up Cronet slots"
    );

    // 2. Cross-origin redirect on daemon SearchHttp fails closed and never contacts evil_base.
    let err = search_with_endpoints(
        &ctx,
        "redirect trap",
        &SearchOptions {
            limit: SearchLimit::new(2).unwrap(),
            provider: SearchProvider::Serper,
            no_cache: true,
            ..SearchOptions::default()
        },
        &endpoints,
    )
    .await
    .expect_err("cross-origin search redirect must fail closed");
    assert!(
        err.to_string().contains("origin changed"),
        "expected SearchRedirectError detail, got: {err}"
    );
    assert_eq!(
        evil_reqs.lock().unwrap().len(),
        0,
        "API key must never be sent to cross-origin redirect target"
    );

    tavily_srv.abort();
    evil_srv.abort();
    redirect_srv.abort();
    assert!(daemon_stop(&state_dir).await.unwrap());
    let _ = daemon_handle.await;
}

#[tokio::test]
async fn typed_fallback_reasons_and_onboarding_coverage_and_zero_key_hint() {
    let _lock = ENV_LOCK.lock().await;
    let state = TempStateDir::new();

    // 1. Zero-key state reports pending onboarding, all-false coverage, and actionable hint.
    let _empty_env = EnvGuard::new(&[]);
    let empty_statuses = search_provider_statuses(state.path()).unwrap();
    let onboarding = pleb::search::search_onboarding(state.path(), &empty_statuses);
    assert_eq!(
        onboarding.state,
        pleb::search::SearchOnboardingState::Pending
    );
    let cov = onboarding.coverage.expect("coverage present");
    assert!(!cov.exact && !cov.semantic && !cov.unmetered);
    assert_eq!(
        pleb::search::zero_key_search_hint(state.path()),
        Some(pleb::search::ZERO_KEY_SEARCH_HINT)
    );
    drop(_empty_env);

    // 2. Configured exact + semantic + unmetered providers flip coverage flags and clear hint.
    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(429, r#"{"message":"rate limited"}"#)
            .with_header("Retry-After", "60")
    })
    .await;
    let (tavily_base, _, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Recovered","url":"https://ok.example/a","content":"body"}]}"#,
        )
    })
    .await;
    let (searx_base, _, searx_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, r#"{"results":[]}"#)).await;

    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-key"),
        ("TAVILY_API_KEY", "t-key"),
        ("SEARXNG_URL", &searx_base),
    ]);
    let statuses = search_provider_statuses(state.path()).unwrap();
    let configured = pleb::search::search_onboarding(state.path(), &statuses);
    assert_eq!(
        configured.state,
        pleb::search::SearchOnboardingState::Configured
    );
    let cov = configured.coverage.expect("coverage present");
    assert!(cov.exact && cov.semantic && cov.unmetered);
    assert_eq!(pleb::search::zero_key_search_hint(state.path()), None);

    // 3. First search hits SearXNG empty -> Brave 429 (rate_limited) -> Tavily succeeds.
    let ctx = test_ctx(state.path().to_path_buf());
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        ..Default::default()
    };
    let opts = SearchOptions {
        limit: SearchLimit::new(3).unwrap(),
        provider: SearchProvider::Auto,
        mode: SearchMode::Exact,
        no_cache: true,
        ..Default::default()
    };
    let first = search_with_endpoints(&ctx, "\"exact symbol\"", &opts, &endpoints)
        .await
        .unwrap();
    assert_eq!(first.provider, "tavily");
    assert_eq!(
        first.fallback_from,
        vec![
            FallbackEntry::new("searxng", FallbackReason::Empty),
            FallbackEntry::new("brave", FallbackReason::RateLimited),
        ]
    );

    // 4. Second search immediately sees Brave in cooldown.
    let second = search_with_endpoints(&ctx, "\"exact symbol 2\"", &opts, &endpoints)
        .await
        .unwrap();
    assert_eq!(second.provider, "tavily");
    assert_eq!(
        second.fallback_from,
        vec![
            FallbackEntry::new("brave", FallbackReason::Cooldown),
            FallbackEntry::new("searxng", FallbackReason::Empty),
        ]
    );

    brave_srv.abort();
    tavily_srv.abort();
    searx_srv.abort();
}

#[tokio::test]
async fn multi_site_exclude_site_after_date_and_site_dropped_results_uncached() {
    let _lock = ENV_LOCK.lock().await;
    let state = TempStateDir::new();

    // 0. IsoDate validation rejects invalid calendar dates and bad formats.
    assert!("2026-05-01".parse::<pleb::arguments::IsoDate>().is_ok());
    assert!("2026-02-29".parse::<pleb::arguments::IsoDate>().is_err());
    assert!("2024-02-29".parse::<pleb::arguments::IsoDate>().is_ok());
    assert!("2026/05/01".parse::<pleb::arguments::IsoDate>().is_err());
    assert!("not-a-date".parse::<pleb::arguments::IsoDate>().is_err());

    // 1. Multi-site query building for web engines.
    assert_eq!(
        build_effective_query("rust async", Some("docs.rs, https://rust-lang.org/")),
        "(site:docs.rs OR site:rust-lang.org) rust async"
    );

    // 2. Tavily receives native include_domains, exclude_domains (host-only), start_date,
    //    and pleb post-filters path exclusions, out-of-site hits, and old dates while keeping undated hits.
    let (tavily_base, tavily_reqs, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[
                {"title":"Allowed New","url":"https://docs.rs/tokio/latest","content":"ok","published_date":"2026-04-10"},
                {"title":"Allowed Undated","url":"https://rust-lang.org/learn","content":"ok2"},
                {"title":"Too Old","url":"https://docs.rs/tokio/old","content":"stale","published_date":"2025-01-01"},
                {"title":"Excluded Path","url":"https://docs.rs/blog/post","content":"skip","published_date":"2026-04-12"},
                {"title":"Excluded Host","url":"https://spam.example/x","content":"skip","published_date":"2026-04-12"},
                {"title":"Out Of Site","url":"https://other.example/y","content":"skip","published_date":"2026-04-12"}
            ]}"#,
        )
    })
    .await;

    let (exa_base, exa_reqs, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[
                {"title":"Exa Hit","url":"https://docs.rs/crate","text":"body","publishedDate":"2026-05-01T00:00:00Z"}
            ]}"#,
        )
    })
    .await;

    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"organic":[
                {"title":"Wrong Host","link":"https://wrong.example/a","snippet":"nope"},
                {"title":"Wrong Host 2","link":"https://wrong2.example/b","snippet":"nope"}
            ]}"#,
        )
    })
    .await;

    let _env = EnvGuard::new(&[
        ("TAVILY_API_KEY", "t-key"),
        ("EXA_API_KEY", "e-key"),
        ("SERPER_API_KEY", "s-key"),
    ]);
    let ctx = test_ctx(state.path().to_path_buf());
    let endpoints = ProviderEndpoints {
        tavily_url: format!("{tavily_base}/search"),
        exa_url: format!("{exa_base}/search"),
        serper_url: format!("{serper_base}/search"),
        ..Default::default()
    };

    let tavily_resp = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            limit: SearchLimit::new(6).unwrap(),
            provider: SearchProvider::Tavily,
            site: Some("docs.rs, rust-lang.org".into()),
            exclude_site: Some("spam.example, docs.rs/blog".into()),
            after: Some("2026-01-01".into()),
            no_cache: true,
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();

    // Verify native Tavily JSON request payload.
    let t_body: serde_json::Value =
        serde_json::from_str(&tavily_reqs.lock().unwrap()[0].body).unwrap();
    assert_eq!(t_body["query"], "tokio runtime");
    assert_eq!(
        t_body["include_domains"],
        serde_json::json!(["docs.rs", "rust-lang.org"])
    );
    assert_eq!(
        t_body["exclude_domains"],
        serde_json::json!(["spam.example"]),
        "path-scoped exclusion must stay in post-filter, not over-exclude whole docs.rs host"
    );
    assert_eq!(t_body["start_date"], "2026-01-01");
    assert!(t_body.get("time_range").is_none());

    // Verify kept/dropped results: Allowed New + Allowed Undated kept; Out Of Site + Excluded Host + Excluded Path dropped by site; Too Old dropped by date.
    let urls: Vec<&str> = tavily_resp.results.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            "https://docs.rs/tokio/latest",
            "https://rust-lang.org/learn"
        ]
    );
    assert_eq!(tavily_resp.site_dropped_results, 3);
    assert!(format_search_status_line(&tavily_resp, 6).contains("Filtered: 3 by site"));

    // 3. Exa receives native includeDomains, excludeDomains, and startPublishedDate.
    let _ = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            limit: SearchLimit::new(3).unwrap(),
            provider: SearchProvider::Exa,
            site: Some("docs.rs,rust-lang.org".into()),
            exclude_site: Some("quora.com".into()),
            after: Some("2026-03-15".into()),
            no_cache: true,
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    let e_body: serde_json::Value =
        serde_json::from_str(&exa_reqs.lock().unwrap()[0].body).unwrap();
    assert_eq!(
        e_body["includeDomains"],
        serde_json::json!(["docs.rs", "rust-lang.org"])
    );
    assert_eq!(e_body["excludeDomains"], serde_json::json!(["quora.com"]));
    assert_eq!(e_body["startPublishedDate"], "2026-03-15T00:00:00.000Z");

    // 4. Web engine (Serper) receives inline operators; when all results are dropped by --site,
    //    site_dropped_results is surfaced and the 0-result response is NOT cached.
    let serper_opts = SearchOptions {
        limit: SearchLimit::new(5).unwrap(),
        provider: SearchProvider::Serper,
        site: Some("docs.rs,rust-lang.org".into()),
        exclude_site: Some("spam.example".into()),
        after: Some("2026-02-01".into()),
        no_cache: false,
        ..Default::default()
    };
    let miss1 = search_with_endpoints(&ctx, "async traits", &serper_opts, &endpoints)
        .await
        .unwrap();
    assert!(miss1.results.is_empty());
    assert_eq!(miss1.site_dropped_results, 2);
    assert!(!miss1.cached);

    let s_body: serde_json::Value =
        serde_json::from_str(&serper_reqs.lock().unwrap()[0].body).unwrap();
    let q = s_body["q"].as_str().unwrap();
    assert!(q.contains("(site:docs.rs OR site:rust-lang.org)"), "{q}");
    assert!(q.contains("-site:spam.example"), "{q}");
    assert!(q.contains("after:2026-02-01"), "{q}");

    // Second identical call must NOT hit cache (still reaches mock server).
    let miss2 = search_with_endpoints(&ctx, "async traits", &serper_opts, &endpoints)
        .await
        .unwrap();
    assert!(!miss2.cached);
    assert_eq!(serper_reqs.lock().unwrap().len(), 2);

    tavily_srv.abort();
    exa_srv.abort();
    serper_srv.abort();
}

#[tokio::test]
async fn search_read_derives_focus_uses_auto_source_unscoped_supports_outline_and_keeps_failed_snippets(
) {
    use pleb::arguments::search::{SearchArguments, SearchReadPlan, DEFAULT_SEARCH_OUTLINE_BYTES};
    use pleb::fetch::BatchItemResult;
    use pleb::policy::SourceMode;
    use pleb::search::{execute_search_read_requests, prepare_search_read_requests};

    // 1. derive_read_focus strips search operators & dangling boolean joiners.
    assert_eq!(
        pleb::search::derive_read_focus("site:docs.rs tokio spawn"),
        Some("tokio spawn".to_string())
    );
    assert_eq!(
        pleb::search::derive_read_focus(
            "(site:docs.rs OR site:rust-lang.org) async trait -site:old.rs after:2025-01-01"
        ),
        Some("async trait".to_string())
    );
    assert_eq!(pleb::search::derive_read_focus("site:docs.rs"), None);

    // 2. SearchArguments validation rules across read_bytes / outline / focus / no_links.
    let outline_args: SearchArguments =
        serde_json::from_value(serde_json::json!({"query": "rust docs", "outline": true})).unwrap();
    let outline_plan = outline_args.validate().unwrap();
    assert_eq!(
        outline_plan.read,
        Some(SearchReadPlan {
            max_bytes: DEFAULT_SEARCH_OUTLINE_BYTES,
            focus: None,
            outline: true,
            no_links: false,
        })
    );
    for bad in [
        serde_json::json!({"query": "q", "focus": "topic"}),
        serde_json::json!({"query": "q", "no_links": true}),
        serde_json::json!({"query": "q", "outline": true, "focus": "topic"}),
        serde_json::json!({"query": "q", "outline": true, "limit": 11}),
        serde_json::json!({"query": "q", "outline": true, "urls_only": true}),
    ] {
        let args: SearchArguments = serde_json::from_value(bad.clone()).unwrap();
        assert!(args.validate().is_err(), "should reject {bad}");
    }

    // 3. Unscoped search-and-read uses SourceMode::Auto + stripped default focus + no_links,
    //    while scoped search-and-read enforces SourceMode::Literal + no_cache + multi-domain search_site.
    let state = TempStateDir::new();
    let ctx = test_ctx(state.path().to_path_buf());
    let hits = vec![SearchResult {
        title: "Tokio Docs".into(),
        url: "https://docs.rs/tokio/latest/tokio/".into(),
        snippet: "Async runtime for Rust".into(),
        published_date: Some("2026-04-01".into()),
        extra_snippets: vec!["Multi-threaded work-stealing scheduler.".into()],
        alternate_urls: vec![],
    }];

    let unscoped = prepare_search_read_requests(
        &ctx,
        &hits,
        "site:docs.rs tokio spawn",
        Vec::new(),
        &SearchReadPlan {
            max_bytes: 3000,
            focus: None,
            outline: false,
            no_links: true,
        },
    )
    .unwrap();
    assert_eq!(unscoped.requests.len(), 1);
    let unscoped_opts = unscoped.requests[0].options();
    assert_eq!(unscoped_opts.source, SourceMode::Auto);
    assert!(!unscoped_opts.no_cache);
    assert!(unscoped_opts.search_site.is_empty());
    assert_eq!(unscoped_opts.extract.focus.as_deref(), Some("tokio spawn"));
    assert!(!unscoped_opts.extract.include_links);

    let scoped = prepare_search_read_requests(
        &ctx,
        &hits,
        "tokio runtime",
        vec!["docs.rs".into(), "rust-lang.org".into()],
        &SearchReadPlan {
            max_bytes: 2000,
            focus: Some("custom focus".into()),
            outline: false,
            no_links: false,
        },
    )
    .unwrap();
    let scoped_opts = scoped.requests[0].options();
    assert_eq!(scoped_opts.source, SourceMode::Literal);
    assert!(scoped_opts.no_cache);
    assert_eq!(scoped_opts.search_site, vec!["docs.rs", "rust-lang.org"]);
    assert_eq!(scoped_opts.extract.focus.as_deref(), Some("custom focus"));

    // 4. Outline mode clears focus and sets outline=true with max_bytes.
    let outlined = prepare_search_read_requests(
        &ctx,
        &hits,
        "tokio runtime",
        Vec::new(),
        &SearchReadPlan {
            max_bytes: 2000,
            focus: None,
            outline: true,
            no_links: false,
        },
    )
    .unwrap();
    assert!(outlined.requests[0].options().extract.outline);
    assert_eq!(outlined.requests[0].options().extract.focus, None);
    assert_eq!(outlined.requests[0].options().extract.max_bytes, Some(2000));

    // 5. Failed candidate fetches preserve paid SearchSnippetFallback metadata end-to-end.
    let (mock_base, _, mock_srv) = spawn_mock_server(|req, _| {
        if req.target.starts_with("/ok") {
            MockHttpResponse::html(
                200,
                "<html><head><title>Guide</title></head><body><main><h1>Intro</h1><p>Tokio spawn executes tasks concurrently.</p><h2>Details</h2><p>More details here.</p></main></body></html>",
            )
        } else {
            MockHttpResponse::html(403, "<html><body>Forbidden</body></html>")
        }
    })
    .await;
    let loop_ctx = std::sync::Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            use_daemon: false,
            allow_local_mcp_batch_for_tests: true,
            ..RuntimeConfig::default()
        })
        .unwrap(),
    );
    let live_hits = vec![
        SearchResult {
            title: "Guide".into(),
            url: format!("{mock_base}/ok"),
            snippet: "Guide snippet".into(),
            published_date: None,
            extra_snippets: vec![],
            alternate_urls: vec![],
        },
        SearchResult {
            title: "Blocked Article".into(),
            url: format!("{mock_base}/blocked"),
            snippet: "Paid snippet preserved on 403".into(),
            published_date: Some("2026-04-02".into()),
            extra_snippets: vec!["Extra paid context".into()],
            alternate_urls: vec![],
        },
    ];
    let prepared = prepare_search_read_requests(
        &loop_ctx,
        &live_hits,
        "tokio spawn",
        Vec::new(),
        &SearchReadPlan {
            max_bytes: 2000,
            focus: None,
            outline: true,
            no_links: false,
        },
    )
    .unwrap();
    let items = execute_search_read_requests(std::sync::Arc::clone(&loop_ctx), prepared).await;
    assert_eq!(items.len(), 2);
    match &items[0] {
        BatchItemResult::Success(ok) => {
            let body = ok.content.as_deref().unwrap_or_default();
            assert!(body.contains("Intro") && body.contains("Details"), "{body}");
        }
        BatchItemResult::Failure(err) => panic!("expected ok item, got: {err:?}"),
    }
    match &items[1] {
        BatchItemResult::Failure(fail) => {
            let fallback = fail
                .search_snippet
                .as_ref()
                .expect("failed item must keep paid search_snippet fallback");
            assert_eq!(fallback.title, "Blocked Article");
            assert_eq!(fallback.snippet, "Paid snippet preserved on 403");
            assert_eq!(fallback.published_date.as_deref(), Some("2026-04-02"));
            assert_eq!(fallback.extra_snippets, vec!["Extra paid context"]);
        }
        BatchItemResult::Success(ok) => panic!("expected failure item, got: {ok:?}"),
    }
    mock_srv.abort();
}
