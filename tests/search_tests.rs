mod common;
#[path = "search_tests/credit_race.rs"]
mod credit_race;
use common::{
    test_runtime_config, MockHttpResponse as CommonHttpResponse, MockHttpServer, TempStateDir,
};
use flate2::{write::GzEncoder, Compression};
use pleb::arguments::SearchLimit;
use pleb::auth::CredentialProvider;
use pleb::context::RuntimeContext;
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
use std::sync::atomic::{AtomicUsize, Ordering};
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
    "PARALLEL_API_KEY",
    "PLEB_PARALLEL_MODE",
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
    RuntimeContext::new(test_runtime_config(&state_dir)).unwrap()
}

fn opts(provider: SearchProvider, limit: u64) -> SearchOptions {
    SearchOptions {
        limit: SearchLimit::new(limit).unwrap(),
        provider,
        ..SearchOptions::default()
    }
}

fn opts_p(provider: SearchProvider) -> SearchOptions {
    SearchOptions {
        provider,
        ..SearchOptions::default()
    }
}

fn result_at(url: &str, title: &str, snippet: &str) -> SearchResult {
    SearchResult {
        title: title.to_string(),
        url: url.to_string(),
        snippet: snippet.to_string(),
        published_date: None,
        extra_snippets: vec![],
        alternate_urls: vec![],
        is_image: false,
        note: None,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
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
            let (recorded_req, handler_req) = (recorded_clone.clone(), handler.clone());
            let idx = count;
            count += 1;
            tokio::spawn(async move {
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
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
                let mut parts = lines.next().unwrap_or("").split_whitespace();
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

async fn spawn_hung_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let asked_srv = Arc::clone(&asked);
    let handle = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            asked_srv.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    (format!("http://{addr}"), asked, handle)
}

const BRAVE_OK: &str = r#"{"web":{"results":[{"title":"From Brave","url":"https://brave.example","description":"b"}]}}"#;
const TAVILY_OK: &str =
    r#"{"results":[{"title":"From Tavily","url":"https://tavily.example","content":"t"}]}"#;
const SERPER_OK: &str =
    r#"{"organic":[{"title":"From Serper","link":"https://serper.example","snippet":"s"}]}"#;
const EXA_OK: &str =
    r#"{"results":[{"title":"From Exa","url":"https://exa.example","highlights":["e"]}]}"#;

const DDG_FIXTURE: &str = r#"
<html>
<body>
<div class="results">
  <div class="result results_links results_links_deep web-result">
    <div class="result__body">
      <h2 class="result__title">
        <a class="result__a" href="//duckduckgo.com/y.js?ad_domain=ad.example">Sponsored Result</a>
      </h2>
      <div class="result__snippet">Ad copy</div>
    </div>
  </div>
  <div class="result results_links results_links_deep web-result">
    <div class="result__body">
      <h2 class="result__title">
        <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=abc123">Rust   Programming
          Language</a>
      </h2>
      <div class="result__snippet">A   language empowering   everyone to build reliable software.</div>
    </div>
  </div>
  <div class="result results_links results_links_deep web-result">
    <div class="result__body">
      <h2 class="result__title">
        <a class="result__a" href="https://doc.rust-lang.org/book/">The Rust Programming Language - Book</a>
      </h2>
      <div class="result__snippet">The official book on the Rust programming language.</div>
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

    let compact = parse_brave_json(payload, 2, false).unwrap();
    assert_eq!(compact.len(), 2);
    assert!(compact[0].extra_snippets.is_empty());
    assert!(!serde_json::to_string(&compact[0])
        .unwrap()
        .contains("extra_snippets"));

    let results = parse_brave_json(payload, 2, true).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].title, "First & Best");
    assert_eq!(results[0].url, "https://a.example");
    assert_eq!(results[0].snippet, "Rust & 'Cargo' guide");
    assert_eq!(results[0].extra_snippets, vec!["First extra line"]);
    assert_eq!(results[1].title, "Second");
    assert!(results[1].extra_snippets.is_empty());

    assert!(serde_json::to_string(&results)
        .unwrap()
        .contains("extra_snippets"));
    assert!(!serde_json::to_string(&results[1])
        .unwrap()
        .contains("extra_snippets"));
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
        clean_ddg_url(
            "//duckduckgo.com/l/?uddg=https%3A%2F%2Fen.wikipedia.org%2Fwiki%2FRust_%28programming_language%29&rut=xyz"
        ),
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
    assert!(build_ddg_search_url("rust", Some(Freshness::Month)).contains("df=m"));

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
        estimated_credits: None,
        surcharge_warning: None,
        warning: None,
        site_source: None,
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
                published_date: Some("2024-05-22".to_string()),
                extra_snippets: vec!["More context".to_string()],
                alternate_urls: vec!["https://mirror.example/example".to_string()],
                ..result_at("https://example.com", "Example", "A sample result")
            },
            result_at("https://two.example", "Two", "Second"),
        ],
        timing_ms: 1410,
        paced_ms: 950,
        collapsed_duplicates: 2,
        site_dropped_results: 0,
        fallback_from: vec![FallbackEntry::new("brave", FallbackReason::RateLimited)],
        cached: false,
        estimated_credits: None,
        surcharge_warning: None,
        warning: None,
        site_source: None,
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
        assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
    }
    assert_eq!(days_from_civil(1970, 1, 1), 0);

    assert_eq!(parse_retry_after("0", 1_000), Some(5));
    assert_eq!(parse_retry_after("42", 1_000), Some(42));
    assert_eq!(parse_retry_after("999", 1_000), Some(300));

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
    assert!(is_lexical_needle("\"exact phrase\""));
    assert!(is_lexical_needle("find std::sync::Arc usage"));
    assert!(is_lexical_needle("rust E0382 borrow checker"));
    assert!(is_lexical_needle("socket ERR_CONNECTION_REFUSED"));
    assert!(is_lexical_needle("crash at 0xdeadbeef"));
    assert!(is_lexical_needle("check src/search/mod.rs"));
    assert!(is_lexical_needle("tokio-rs/tokio spawn"));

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
            r#"{"results":[{"title":"<b>Tokio</b> Spawn","url":"https://docs.rs/tokio/latest/tokio/fn.spawn.html","content":"First chunk text [...] Second <em>chunk</em> [...] Third chunk"}]}"#,
        )
    })
    .await;
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"organic":[{"title":"Rust E0382","link":"https://doc.rust-lang.org/error_codes/E0382.html","snippet":"Borrow of moved value","sitelinks":[{"title":"Ownership","link":"https://doc.rust-lang.org/book/ch04.html","snippet":"Move semantics"},{"title":"Clone","link":"https://doc.rust-lang.org/std/clone/"}]}]}"#,
        )
    })
    .await;
    let (exa_base, exa_reqs, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Local-First CRDTs","url":"https://inkandswitch.com/local-first/","highlights":["Primary highlight","Secondary highlight"],"text":"Fallback body text"},{"url":"https://www.inkandswitch.com/crdt/","text":"Fallback text only"}]}"#,
        )
    })
    .await;
    let (searx_base, searx_reqs, searx_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"One","url":"https://one.example","content":"First"},{"title":"Two","url":"https://two.example","content":"Second"},{"title":"Three","url":"https://three.example","content":"Third"}]}"#,
        )
    })
    .await;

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
    let ctx = test_ctx(state_dir);

    let resp = search_with_endpoints(
        &ctx,
        "spawn task",
        &SearchOptions {
            freshness: Some(Freshness::Week),
            site: Some("https://docs.rs/tokio/".to_string()),
            extra_snippets: true,
            ..opts(SearchProvider::Tavily, 5)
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
    assert_eq!(tbody["max_results"], 10);
    assert_eq!(tbody["search_depth"], "advanced");
    assert_eq!(tbody["chunks_per_source"], 3);
    assert_eq!(tbody["time_range"], "week");
    assert_eq!(tbody["include_domains"], serde_json::json!(["docs.rs"]));
    assert_eq!(tbody["query"], "site:docs.rs/tokio spawn task");

    let resp = search_with_endpoints(
        &ctx,
        "E0382",
        &SearchOptions {
            freshness: Some(Freshness::Month),
            extra_snippets: true,
            ..opts(SearchProvider::Serper, 4)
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
    assert_eq!(sbody["num"], 10);
    assert_eq!(sbody["tbs"], "qdr:m");

    let resp = search_with_endpoints(
        &ctx,
        "local-first crdt",
        &SearchOptions {
            freshness: Some(Freshness::Day),
            site: Some("https://inkandswitch.com/".to_string()),
            extra_snippets: true,
            ..opts(SearchProvider::Exa, 3)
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
    assert_eq!(ebody["numResults"], 10);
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

    let resp = search_with_endpoints(
        &ctx,
        "rust",
        &SearchOptions {
            freshness: Some(Freshness::Day),
            ..opts(SearchProvider::Searxng, 2)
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

    for srv in [tavily_srv, serper_srv, exa_srv, searx_srv] {
        srv.abort();
    }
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
            MockHttpResponse::html(200, "<html><body><div class='anomaly-modal'>Unfortunately, bots use DuckDuckGo too.</div></body></html>")
        }
    })
    .await;
    let endpoints = ProviderEndpoints {
        ddg_url: format!("{ddg_base}/html/"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());

    let err = search_with_endpoints(
        &ctx,
        "rust",
        &opts(SearchProvider::DuckDuckGo, 3),
        &endpoints,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("202"));
    let now = now_secs();
    let ddg_entry = &provider_health_summary(&state_dir).unwrap()["duckduckgo"];
    assert_eq!(ddg_entry.last_error_status, Some(202));
    let rem = ddg_entry.cooldown_until_epoch_secs.saturating_sub(now);
    assert!(
        (10..=16).contains(&rem),
        "expected ~15s cooldown, got {rem}s"
    );

    clear_search_state(&state_dir).unwrap();
    let err = search_with_endpoints(
        &ctx,
        "rust",
        &opts(SearchProvider::DuckDuckGo, 3),
        &endpoints,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("challenge"));
    let ddg_entry = &provider_health_summary(&state_dir).unwrap()["duckduckgo"];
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
        match req.headers.get("x-subscription-token").map(String::as_str).unwrap_or("") {
            "key-429-int" => MockHttpResponse::json(429, r#"{"error":"rate"}"#).with_header("Retry-After", "45"),
            "key-429-date" => {
                let target = now_secs() + 120;
                let (y, m, d) = civil_from_days((target / 86_400) as i64);
                let rem = target % 86_400;
                let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
                let imf = format!("Thu, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT", months[(m - 1) as usize], rem / 3600, (rem % 3600) / 60, rem % 60);
                MockHttpResponse::json(429, r#"{"error":"rate"}"#).with_header("Retry-After", imf)
            }
            "key-401" => MockHttpResponse::json(401, r#"{"error":"unauthorized"}"#),
            "key-432" => MockHttpResponse::json(432, r#"{"error":"plan limit"}"#),
            "key-403-waf" => MockHttpResponse::html(403, "<html>Cloudflare WAF</html>"),
            "key-400" => MockHttpResponse::json(400, r#"{"error":"bad query"}"#),
            _ => MockHttpResponse::json(200, r#"{"web":{"results":[{"title":"Brave OK","url":"https://brave.example","description":"ok"}]}}"#),
        }
    })
    .await;
    let (tavily_base, _tavily_reqs, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(200, r#"{"results":[{"title":"Tavily Fallback","url":"https://tavily.example","content":"ok"}]}"#)
    })
    .await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());

    {
        let _env = EnvGuard::new(&[
            ("BRAVE_API_KEY", "key-429-int"),
            ("TAVILY_API_KEY", "tvly-ok"),
        ]);
        let resp = search_with_endpoints(
            &ctx,
            "general query",
            &opts(SearchProvider::Auto, 3),
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "tavily");
        let rem = search_provider_statuses(&state_dir).unwrap()["brave"].cooldown_remaining_secs;
        assert!(
            (40..=46).contains(&rem),
            "expected ~45s cooldown, got {rem}s"
        );
    }

    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-429-date")]);
        let _ = search_with_endpoints(
            &ctx,
            "date retry",
            &opts(SearchProvider::Brave, 3),
            &endpoints,
        )
        .await
        .unwrap_err();
        let rem = search_provider_statuses(&state_dir).unwrap()["brave"].cooldown_remaining_secs;
        assert!(
            (110..=125).contains(&rem),
            "expected ~120s IMF-fixdate cooldown, got {rem}s"
        );
    }

    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-432")]);
        let _ = search_with_endpoints(
            &ctx,
            "quota limit",
            &opts(SearchProvider::Brave, 3),
            &endpoints,
        )
        .await
        .unwrap_err();
        let statuses = search_provider_statuses(&state_dir).unwrap();
        assert!(statuses["brave"].cooldown_remaining_secs > 80_000);
        assert_eq!(statuses["brave"].last_error_status, Some(432));
    }

    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-401"), ("TAVILY_API_KEY", "tvly-ok")]);
        let resp = search_with_endpoints(
            &ctx,
            "general query",
            &opts(SearchProvider::Auto, 3),
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "tavily");
        let statuses = search_provider_statuses(&state_dir).unwrap();
        assert!(statuses["brave"].cooldown_remaining_secs > 80_000);
        assert_eq!(statuses["brave"].last_error_status, Some(401));

        let reqs_before = brave_reqs.lock().unwrap().len();
        let resp2 = search_with_endpoints(
            &ctx,
            "another query",
            &opts(SearchProvider::Auto, 3),
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp2.provider, "tavily");
        assert_eq!(brave_reqs.lock().unwrap().len(), reqs_before);

        std::env::set_var("BRAVE_API_KEY", "key-good-rotated");
        assert_eq!(
            search_provider_statuses(&state_dir).unwrap()["brave"].cooldown_remaining_secs,
            0
        );
        let resp3 = search_with_endpoints(
            &ctx,
            "rotated query",
            &opts(SearchProvider::Brave, 3),
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp3.provider, "brave");
        let statuses_cleared = search_provider_statuses(&state_dir).unwrap();
        assert_eq!(statuses_cleared["brave"].cooldown_remaining_secs, 0);
        assert_eq!(statuses_cleared["brave"].last_error_status, None);
    }

    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-403-waf")]);
        let _ = search_with_endpoints(
            &ctx,
            "waf query",
            &opts(SearchProvider::Brave, 3),
            &endpoints,
        )
        .await
        .unwrap_err();
        let rem = search_provider_statuses(&state_dir).unwrap()["brave"].cooldown_remaining_secs;
        assert!(
            (290..=301).contains(&rem),
            "expected ~300s WAF cooldown, got {rem}s"
        );
        clear_provider_cooldown(&state_dir, CredentialProvider::Brave).unwrap();
        assert_eq!(
            search_provider_statuses(&state_dir).unwrap()["brave"].cooldown_remaining_secs,
            0
        );
    }

    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[("BRAVE_API_KEY", "key-400")]);
        let _ = search_with_endpoints(
            &ctx,
            "bad query",
            &opts(SearchProvider::Brave, 3),
            &endpoints,
        )
        .await
        .unwrap_err();
        assert_eq!(
            search_provider_statuses(&state_dir).unwrap()["brave"].cooldown_remaining_secs,
            0
        );
    }

    brave_srv.abort();
    tavily_srv.abort();
}

#[tokio::test]
async fn brave_burst_spillover_and_intent_routing() {
    use pleb::search::state::{reserve_dispatch_with_seq_sync, DispatchDecision};
    use pleb::search::ConcreteProvider;

    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    let (brave_base, _, brave_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, BRAVE_OK)).await;
    let (tavily_base, _, tavily_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, TAVILY_OK)).await;
    let (serper_base, _, serper_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, SERPER_OK)).await;
    let (exa_base, _, exa_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, EXA_OK)).await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        serper_url: format!("{serper_base}/search"),
        exa_url: format!("{exa_base}/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-key"),
        ("TAVILY_API_KEY", "t-key"),
        ("SERPER_API_KEY", "s-key"),
        ("EXA_API_KEY", "e-key"),
    ]);

    let r1 = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions {
            site: Some("docs.rs".to_string()),
            ..opts(SearchProvider::Auto, 3)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r1.provider, "brave");

    let burst_dir = TempStateDir::new();
    let ordered = [ConcreteProvider::Brave, ConcreteProvider::Tavily];
    let fps = std::collections::BTreeMap::from([
        (ConcreteProvider::Brave, "b-fp".to_string()),
        (ConcreteProvider::Tavily, "t-fp".to_string()),
    ]);
    let d1 = reserve_dispatch_with_seq_sync(burst_dir.path(), &ordered, &[], &fps, 10_000, 10_000)
        .unwrap();
    assert!(matches!(
        d1,
        DispatchDecision::Selected {
            provider: ConcreteProvider::Brave,
            wait_ms: 0,
            ..
        }
    ));
    let d2 = reserve_dispatch_with_seq_sync(burst_dir.path(), &ordered, &[], &fps, 11_099, 10_000)
        .unwrap();
    assert!(matches!(
        d2,
        DispatchDecision::Selected {
            provider: ConcreteProvider::Tavily,
            wait_ms: 0,
            ..
        }
    ));

    let conserve_dir = TempStateDir::new();
    let conserved = [ConcreteProvider::Tavily];
    reserve_dispatch_with_seq_sync(
        conserve_dir.path(),
        &ordered,
        &conserved,
        &fps,
        10_000,
        10_000,
    )
    .unwrap();
    let held = reserve_dispatch_with_seq_sync(
        conserve_dir.path(),
        &ordered,
        &conserved,
        &fps,
        11_000,
        10_000,
    )
    .unwrap();
    assert!(matches!(
        held,
        DispatchDecision::Selected {
            provider: ConcreteProvider::Brave,
            wait_ms: 100,
            ..
        }
    ));

    let d3 = reserve_dispatch_with_seq_sync(burst_dir.path(), &ordered, &[], &fps, 11_100, 10_000)
        .unwrap();
    assert!(matches!(
        d3,
        DispatchDecision::Selected {
            provider: ConcreteProvider::Brave,
            wait_ms: 0,
            ..
        }
    ));

    let r3 = search_with_endpoints(
        &ctx,
        "E0382 borrow of moved value",
        &SearchOptions {
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Auto, 3)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r3.provider, "serper");

    let r4 = search_with_endpoints(
        &ctx,
        "local first collaborative software",
        &SearchOptions {
            mode: SearchMode::Semantic,
            ..opts(SearchProvider::Auto, 3)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r4.provider, "exa");

    clear_search_state(&state_dir).unwrap();
    let r5 = search_with_endpoints(
        &ctx,
        "rust async streams",
        &SearchOptions {
            extra_snippets: true,
            ..opts(SearchProvider::Auto, 3)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(r5.provider, "brave");

    for srv in [brave_srv, tavily_srv, serper_srv, exa_srv] {
        srv.abort();
    }
}

#[tokio::test]
async fn federated_rrf_merging_partial_failure_tie_breaking_and_zero_key_degradation() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

    let (brave_base, brave_reqs, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"web":{"results":[{"title":"Shared Guide","url":"https://shared.example/guide/","description":"Short","extra_snippets":["E1","E2","E3","E4"]},{"title":"Shared Dup","url":"https://shared.example/guide?utm_source=brave","description":"Dup"},{"title":"Brave Unique","url":"https://tie-b.example","description":"Brave tie"}]}}"#,
        )
    })
    .await;
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, idx| {
        if idx == 1 {
            return MockHttpResponse::json(500, r#"{"error":"upstream"}"#);
        }
        MockHttpResponse::json(
            200,
            r#"{"organic":[{"title":"Protocol migration guide | Docs","link":"https://tie-s.example","snippet":"Migrate storage clients by updating the connection profile and restarting each reader individually."},{"title":"Shared Guide","link":"https://shared.example/guide","snippet":"Much richer and longer primary snippet from Serper","sitelinks":[{"title":"S1","snippet":"Extra 5"},{"title":"S2","snippet":"Extra 6 should be capped"}]}]}"#,
        )
    })
    .await;
    let (exa_base, exa_reqs, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Protocol migration guide - Archive","url":"https://tie-e.example","highlights":["Migrate storage clients by updating the connection profile and restarting each reader individually."]}]}"#,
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
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());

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
                extra_snippets: true,
                budget: Some(pleb::search::BudgetPolicy::Ignore),
                ..opts(SearchProvider::Federated, 3)
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "federated");
        assert_eq!(resp.providers_used, vec!["brave", "serper", "exa"]);
        assert_eq!(resp.results.len(), 3);
        assert_eq!(resp.results[0].url, "https://shared.example/guide/");
        assert_eq!(
            resp.results[0].snippet,
            "Much richer and longer primary snippet from Serper"
        );
        assert_eq!(resp.results[0].extra_snippets.len(), 5);
        assert_eq!(resp.results[1].url, "https://tie-s.example");
        assert_eq!(resp.results[1].alternate_urls, ["https://tie-e.example"]);
        assert_eq!(resp.collapsed_duplicates, 1);
        assert_eq!(resp.results[2].url, "https://tie-b.example");
        assert!(brave_reqs.lock().unwrap()[0].target.contains("count=10"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serper_reqs.lock().unwrap()[0].body)
                .unwrap()["num"],
            10
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&exa_reqs.lock().unwrap()[0].body).unwrap()
                ["numResults"],
            10
        );

        clear_search_state(&state_dir).unwrap();
        let resp2 = search_with_endpoints(
            &ctx,
            "rust reqwest",
            &opts(SearchProvider::Federated, 5),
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

    clear_search_state(&state_dir).unwrap();
    {
        let _env = EnvGuard::new(&[]);
        let resp = search_with_endpoints(
            &ctx,
            "rust",
            &opts(SearchProvider::Federated, 5),
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(resp.provider, "federated");
        assert_eq!(resp.providers_used, vec!["duckduckgo"]);
        assert_eq!(resp.results.len(), 2);
    }

    for srv in [brave_srv, serper_srv, exa_srv, ddg_srv] {
        srv.abort();
    }
}

#[test]
fn deduplicate_search_results_collapses_url_aliases_and_cross_posts_without_false_positives() {
    let pg = "The PostgreSQL dialect accepts the column type, the distance operators and the hnsw indexes of the pgvector extension.";
    let sur = "Being able to add functions just like that means that new functionality can be added today to your existing SurrealDB version with two DEFINE statements.";
    let input = vec![
        result_at(
            "https://surrealdb.com/docs/reference/protocols/sql-compatibility",
            "PostgreSQL and MySQL compatibility matrix | SurrealDB Docs",
            pg,
        ),
        SearchResult {
            published_date: Some("2025-04-10".to_string()),
            ..result_at(
                "https://surrealdb.com/docs/reference/rest-api/sql-compatibility",
                "PostgreSQL and MySQL compatibility matrix | REST API | Database",
                pg,
            )
        },
        result_at(
            "https://surrealdb.com/docs/reference/protocols/sql-compatibility?utm_source=test",
            "PostgreSQL and MySQL compatibility matrix",
            "Short",
        ),
        result_at(
            "https://surrealdb.com/blog/how-to-use-surrealism",
            "How to use Surrealism to build your own SurrealDB extensions | SurrealDB",
            sur,
        ),
        result_at(
            "https://dev.to/surrealdb/how-to-use-surrealism-1dj8",
            "How to use Surrealism to build your own custom SurrealDB extensions - DEV Community",
            sur,
        ),
        result_at(
            "https://surrealdb.com/docs/reference/protocols/postgres-protocol",
            "Postgres wire protocol | SurrealDB Docs",
            "Connect with standard Postgres clients and drivers over wire protocol v3.",
        ),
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
        extra_snippets: vec![extra.into()],
        ..result_at(&format!("https://docs.example/{path}"), title, &snippet)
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

    let sibling = result(
        "create",
        "API Reference | Create Pet - Acme",
        list.snippet.clone(),
        "Create excerpt",
    );
    let (siblings, collapsed) = deduplicate_search_results(vec![list.clone(), sibling], 2, true);
    assert_eq!(siblings.len(), 2);
    assert_eq!(collapsed, 0);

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
        &opts_p(SearchProvider::Brave),
        &ProviderEndpoints {
            brave_url: format!("{origin}/web/search"),
            ..Default::default()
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
async fn brave_same_origin_redirect_cannot_spend_twice() {
    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "redirect-test-key")]);
    let (origin, requests, server) = spawn_mock_server(|_, idx| {
        if idx == 0 {
            MockHttpResponse::json(302, "").with_header("Location", "/redirected")
        } else {
            MockHttpResponse::json(200, r#"{"web":{"results":[{"title":"Rust","url":"https://example.com/rust","description":"Rust documentation"}]}}"#)
        }
    })
    .await;

    let dir = TempStateDir::new();
    let response = search_with_endpoints(
        &test_ctx(dir.path().to_path_buf()),
        "rust",
        &opts_p(SearchProvider::Brave),
        &ProviderEndpoints {
            brave_url: format!("{origin}/web/search"),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    server.abort();
    assert!(
        response
            .to_string()
            .contains("prevent a second provider request"),
        "{response:#}"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers["x-subscription-token"],
        "redirect-test-key"
    );
}

#[tokio::test]
async fn search_rejects_oversized_plain_and_gzip_provider_responses() {
    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "oversize-test-key")]);
    const LIMIT: usize = 4 * 1024 * 1024;
    let body = format!(
        r#"{{"web":{{"results":[]}},"padding":"{}"}}"#,
        "a".repeat(LIMIT)
    );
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
            &opts_p(SearchProvider::Brave),
            &ProviderEndpoints {
                brave_url: format!("{origin}/web/search"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        server.abort();
        assert_eq!(
            err.to_string(),
            format!("brave search response exceeded {LIMIT} byte limit")
        );
        assert_eq!(
            search_provider_statuses(dir.path()).unwrap()["brave"].last_error_status,
            Some(200)
        );
    }
}

#[tokio::test]
async fn daemon_and_direct_oversized_search_responses_match_status_state_and_stats() {
    use pleb::daemon::{daemon_ping, daemon_stop};
    use pleb::history::{
        list_history, update_history_config, HistoryConfigUpdate, HistoryMode, HistoryPayload,
        HistoryQueryFilter,
    };
    use pleb::stats::{query_stats, StatsQuery};

    let _env_lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "oversize-diff-key")]);
    const LIMIT: usize = 4 * 1024 * 1024;
    let plain_body = format!(
        r#"{{"web":{{"results":[]}},"padding":"{}"}}"#,
        "a".repeat(LIMIT)
    );
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(plain_body.as_bytes()).unwrap();
    let compressed_body = encoder.finish().unwrap();
    assert!(compressed_body.len() < LIMIT);

    let mut gzip_mock = MockHttpResponse::json(200, "").with_header("Content-Encoding", "gzip");
    gzip_mock.body = compressed_body;

    struct Snapshot {
        err: String,
        last_error_status: Option<u16>,
        health_error_status: Option<u16>,
        requests: u64,
        failed: u64,
        errors: std::collections::BTreeMap<String, u64>,
        failure_kind: String,
        failure_status: Option<u16>,
        attempt_outcome: String,
        attempt_status: Option<u16>,
    }

    for (label, mock) in [
        ("plain", MockHttpResponse::json(200, plain_body)),
        ("gzip", gzip_mock),
    ] {
        let (origin, reqs, server) = spawn_mock_server(move |_, _| mock.clone()).await;
        let endpoints = ProviderEndpoints {
            brave_url: format!("{origin}/web/search"),
            ..Default::default()
        };

        let mut snapshots = Vec::new();
        for use_daemon in [false, true] {
            let dir = TempStateDir::new();
            update_history_config(
                dir.path(),
                HistoryConfigUpdate {
                    mode: Some(HistoryMode::Metadata),
                    include_local: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
            let mut cfg = test_runtime_config(dir.path());
            cfg.use_daemon = use_daemon;
            if use_daemon {
                cfg.daemon_executable = Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb")));
            }
            let ctx = RuntimeContext::new(cfg).unwrap();

            let err = search_with_endpoints(
                &ctx,
                "rust",
                &SearchOptions {
                    no_cache: true,
                    ..opts_p(SearchProvider::Brave)
                },
                &endpoints,
            )
            .await
            .expect_err("oversized HTTP 200 search response must fail");

            let daemon_was_running = if use_daemon {
                let running = daemon_ping(dir.path()).await.is_some();
                let stopped = daemon_stop(dir.path()).await.unwrap_or(false);
                running && stopped
            } else {
                true
            };
            assert!(
                daemon_was_running,
                "{label}: expected live daemon to serve and stop cleanly"
            );

            let status = &search_provider_statuses(dir.path()).unwrap()["brave"];
            let health = &provider_health_summary(dir.path()).unwrap()["brave"];
            // Both records share the settlement time, after daemon startup and transfer.
            // Read this attempt's event before query_stats compacts the journal.
            let event = std::fs::read_to_string(dir.path().join("stats/journal.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|e| e["e"]["k"] == "search_provider" && e["e"]["provider"] == "brave")
                .expect("Brave settlement event");
            assert_eq!(
                health.cooldown_until_epoch_secs,
                event["ts"].as_u64().unwrap() + 60,
                "{label} use_daemon={use_daemon}"
            );
            let stats = query_stats(
                dir.path(),
                &StatsQuery {
                    include_failures: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let brave_usage = &stats.search.unwrap().providers["brave"].usage;
            let failures = stats.failures.unwrap().entries;
            assert_eq!(failures.len(), 1, "{label} use_daemon={use_daemon}");

            let hist = list_history(
                dir.path(),
                &HistoryQueryFilter {
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(hist.records.len(), 1, "{label} use_daemon={use_daemon}");
            let HistoryPayload::Search(receipt) = &hist.records[0].payload else {
                panic!("{label}: expected Search history receipt");
            };
            assert_eq!(receipt.attempts.len(), 1, "{label} use_daemon={use_daemon}");
            let attempt = &receipt.attempts[0];
            assert_eq!(attempt.provider, "brave");

            snapshots.push(Snapshot {
                err: err.to_string(),
                last_error_status: status.last_error_status,
                health_error_status: health.last_error_status,
                requests: brave_usage.requests,
                failed: brave_usage.failed,
                errors: brave_usage.errors.clone(),
                failure_kind: failures[0].kind.clone(),
                failure_status: failures[0].status,
                attempt_outcome: attempt.outcome.clone(),
                attempt_status: attempt.status_code,
            });
        }

        server.abort();
        assert_eq!(reqs.lock().unwrap().len(), 2, "{label}: one hit per mode");
        let [direct, daemon] = snapshots.try_into().ok().unwrap();
        let expected_err = format!("brave search response exceeded {LIMIT} byte limit");
        let expected_errors = std::collections::BTreeMap::from([("http_error".to_string(), 1)]);

        assert_eq!(direct.err, expected_err, "{label}");
        assert_eq!(daemon.err, direct.err, "{label}");
        assert_eq!(direct.last_error_status, Some(200), "{label}");
        assert_eq!(
            daemon.last_error_status, direct.last_error_status,
            "{label}"
        );
        assert_eq!(direct.health_error_status, Some(200), "{label}");
        assert_eq!(
            daemon.health_error_status, direct.health_error_status,
            "{label}"
        );
        assert_eq!(direct.requests, 1, "{label}");
        assert_eq!(daemon.requests, direct.requests, "{label}");
        assert_eq!(direct.failed, 1, "{label}");
        assert_eq!(daemon.failed, direct.failed, "{label}");
        assert_eq!(direct.errors, expected_errors, "{label}");
        assert_eq!(daemon.errors, direct.errors, "{label}");
        assert_eq!(direct.failure_kind, "http_error", "{label}");
        assert_eq!(daemon.failure_kind, direct.failure_kind, "{label}");
        assert_eq!(direct.failure_status, Some(200), "{label}");
        assert_eq!(daemon.failure_status, direct.failure_status, "{label}");
        assert_eq!(direct.attempt_outcome, "http_error", "{label}");
        assert_eq!(daemon.attempt_outcome, direct.attempt_outcome, "{label}");
        assert_eq!(direct.attempt_status, Some(200), "{label}");
        assert_eq!(daemon.attempt_status, direct.attempt_status, "{label}");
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
            &opts_p(provider),
            &ProviderEndpoints {
                brave_url: format!("{origin}{path}"),
                ddg_url: format!("{origin}{path}"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(result.to_string().contains(message), "{result}");
        if provider == SearchProvider::Brave {
            let statuses = search_provider_statuses(dir.path()).unwrap();
            assert!((cooldown - 5..=cooldown).contains(&statuses["brave"].cooldown_remaining_secs));
        } else {
            let remaining = provider_health_summary(dir.path()).unwrap()["duckduckgo"]
                .cooldown_until_epoch_secs
                .saturating_sub(now_secs());
            assert!((cooldown - 5..=cooldown).contains(&remaining));
        }
    }
    server.abort();
}

#[tokio::test]
async fn brave_search_suppresses_unrequested_extra_snippets_and_tracks_fallback_and_dedup() {
    let _env_lock = ENV_LOCK.lock().await;
    let state_dir_guard = TempStateDir::new();
    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"web":{"results":[{"title":"Compatibility matrix | Docs","url":"https://docs.example/protocols/compat","description":"Feature-by-feature compatibility matrix covering queries, writes, DDL, and transactions.","extra_snippets":["Unrequested excerpt one","Unrequested excerpt two"]},{"title":"Compatibility matrix | REST","url":"https://docs.example/rest/compat","description":"Feature-by-feature compatibility matrix covering queries, writes, DDL, and transactions.","extra_snippets":["Duplicate excerpt"]}]}}"#,
        )
    })
    .await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir_guard.path().to_path_buf());
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "b-key")]);

    let compact = search_with_endpoints(
        &ctx,
        "compat matrix",
        &opts(SearchProvider::Brave, 6),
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
            extra_snippets: true,
            ..opts(SearchProvider::Brave, 6)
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
    let brave_json = r#"{"web":{"results":[{"title":"ISO Result","url":"https://example.com/a","description":"desc","page_age":"2024-05-22T14:30:00","age":"May 22, 2024"},{"title":"Relative Fallback","url":"https://example.com/b","description":"desc","age":"3 days ago"}]}}"#;
    let brave = parse_brave_json(brave_json, 5, false).unwrap();
    assert_eq!(brave[0].published_date.as_deref(), Some("2024-05-22"));
    assert_eq!(brave[1].published_date.as_deref(), Some("3 days ago"));

    let tavily_json = r#"{"results":[{"title":"Tavily Hit","url":"https://example.com/t","content":"text","published_date":"2026-06-12T00:00:00Z"}]}"#;
    assert_eq!(
        parse_tavily_json(tavily_json, 5, false).unwrap()[0]
            .published_date
            .as_deref(),
        Some("2026-06-12")
    );

    let summary = "A long verbatim shared summary sentence that ensures the deduplicator merges these two aliases cleanly together.";
    let (deduped, _) = deduplicate_search_results(
        vec![
            SearchResult {
                published_date: Some("2 days ago".into()),
                ..result_at("https://a.example/story", "Same Story | Site A", summary)
            },
            SearchResult {
                published_date: Some("2026-12-01".into()),
                ..result_at("https://b.example/story", "Same Story | Site B", summary)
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
    .map(|path| result_at(&format!("https://example.org/{path}"), path, ""));
    let (kept, collapsed) = deduplicate_search_results(results.into(), 10, false);
    assert_eq!(collapsed, 1);
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[0].url, "https://example.org/foo/");
}

#[tokio::test]
async fn firecrawl_millisecond_period_refreshes_a_migrated_ceiling() {
    use pleb::search::{migrate_session, refresh_stale_budgets, BudgetSource, UsageEndpoints};

    let _lock = ENV_LOCK.lock().await;
    let key = "firecrawl-fixture";
    let _env = EnvGuard::new(&[("FIRECRAWL_API_KEY", key)]);
    let dir = TempStateDir::new();
    let now = now_secs();
    let legacy = serde_json::json!({"firecrawl": {
        "key_fingerprint": &pleb::sha256_hex(key.as_bytes())[..16],
        "budget": {"source": "usage_endpoint", "remaining": 17, "limit": 1000,
                   "observed_at_epoch_secs": now - 60}
    }});
    dir.write_private_file("search-state.json", legacy.to_string());
    let migrated = migrate_session(dir.path(), true).unwrap();
    assert_eq!(migrated.limits_only, ["firecrawl"]);
    let status = || {
        search_provider_statuses(dir.path()).unwrap()["firecrawl"]
            .budget
            .clone()
            .unwrap()
    };
    assert!(!status().balance_known);

    // The v2 usage endpoint returns a millisecond component on both cycle dates.
    let stamp = |t| pleb::search::state::format_rfc3339_utc(t).replace('Z', ".523Z");
    let end = now + 86_400;
    let usage = serde_json::json!({"success": true, "data": {
        "remainingCredits": 42, "planCredits": 1000,
        "billingPeriodStart": stamp(now - 86_400), "billingPeriodEnd": stamp(end)
    }});
    let (base, requests, server) =
        spawn_mock_server(move |_, _| MockHttpResponse::json(200, usage.to_string())).await;
    let endpoints = UsageEndpoints {
        firecrawl_url: format!("{base}/v2/team/credit-usage"),
        ..Default::default()
    };
    let ctx = test_ctx(dir.path().to_path_buf());
    refresh_stale_budgets(&ctx, &endpoints, true).await;
    drop(ctx);
    server.abort();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/v2/team/credit-usage");
    let refreshed = status();
    assert_eq!(refreshed.source, Some(BudgetSource::UsageEndpoint));
    assert_eq!(
        (refreshed.remaining, refreshed.limit),
        (Some(42), Some(1000))
    );
    assert!(refreshed.balance_known && !refreshed.free && !refreshed.paid);
    assert_eq!(refreshed.cycle_end_epoch_secs, Some(end + 1));
    assert!(migrate_session(dir.path(), false)
        .unwrap()
        .limits_only
        .is_empty());
}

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
    let (silent_base, asked, silent_srv) = spawn_hung_server().await;

    let endpoints = ProviderEndpoints {
        usage: Some(UsageEndpoints {
            tavily_url: format!("{silent_base}/usage"),
            firecrawl_url: format!("{firecrawl_base}/usage"),
        }),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[
        ("TAVILY_API_KEY", "t-key"),
        ("FIRECRAWL_API_KEY", "f-key"),
        ("SEARXNG_URL", searxng_base.as_str()),
    ]);

    for (round, query) in ["first", "second", "third"].into_iter().enumerate() {
        let start = std::time::Instant::now();
        search_with_endpoints(&ctx, query, &opts_p(SearchProvider::Searxng), &endpoints)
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
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(firecrawl_reqs.lock().unwrap().len(), 1);
    assert_eq!(
        search_provider_statuses(&state_dir).unwrap()["firecrawl"]
            .budget
            .as_ref()
            .unwrap()
            .remaining,
        Some(990)
    );

    std::fs::write(
        state_dir.join("search-state.json"),
        r#"{"tavily":{"month_key":"","month_requests":0,"cooldown_until_epoch_secs":0,"last_used_epoch_ms":0,"key_fingerprint":"previous"}}"#,
    )
    .unwrap();
    for query in ["fourth", "fifth", "sixth"] {
        search_with_endpoints(&ctx, query, &opts_p(SearchProvider::Searxng), &endpoints)
            .await
            .unwrap();
    }
    assert_eq!(asked.load(Ordering::SeqCst), 2);

    silent_srv.abort();
    let _ = silent_srv.await;
    std::fs::remove_file(state_dir.join("search-state.json")).unwrap();
    search_with_endpoints(
        &ctx,
        "seventh",
        &opts_p(SearchProvider::Searxng),
        &endpoints,
    )
    .await
    .unwrap();
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state_dir.join("search-state.json")).unwrap())
            .unwrap();
    let now = now_secs();
    let wait = |provider: &str| {
        state[provider]["budget_refresh_after"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_u64()
            .unwrap()
            - now
    };
    assert!(wait("tavily") <= 300, "{state}");
    assert!(wait("firecrawl") > 3_000, "{state}");
    searxng_srv.abort();
    firecrawl_srv.abort();
}

#[tokio::test]
async fn credit_budgets_route_around_exhausted_and_unknown_providers() {
    use pleb::search::{
        declare_user_budget, AllowancePeriod, BudgetDeclaration, BudgetPolicy, BudgetStanding,
        UsageEndpoints,
    };
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();
    let now = now_secs();

    let (firecrawl_base, firecrawl_reqs, firecrawl_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(200, r#"{"success":true,"data":{"web":[{"url":"https://docs.rs/tokio/a","title":"From Firecrawl","description":"f"}]}}"#)
    })
    .await;
    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(200, BRAVE_OK)
            .with_header("X-RateLimit-Limit", "1, 2000")
            .with_header("X-RateLimit-Remaining", "1, 0")
            .with_header("X-RateLimit-Reset", "1, 86400")
    })
    .await;
    let (serper_base, serper_reqs, serper_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, SERPER_OK)).await;
    let (tavily_base, tavily_reqs, tavily_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, TAVILY_OK)).await;
    let (tavily_usage_base, tavily_usage_reqs, tavily_usage_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(200, r#"{"key":{"usage":1000,"limit":null},"account":{"current_plan":"Researcher","plan_usage":1000,"plan_limit":1000}}"#)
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
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-key"),
        ("TAVILY_API_KEY", "t-key"),
        ("FIRECRAWL_API_KEY", "f-key"),
    ]);

    let r = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            freshness: Some(Freshness::Week),
            site: Some("docs.rs".to_string()),
            ..opts(SearchProvider::Firecrawl, 5)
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
    assert_eq!(body["limit"], 10);
    assert_eq!(body["sources"][0]["type"], "web");
    assert_eq!(body["sources"][0]["tbs"], "qdr:w");
    assert_eq!(body["enrichment"], false);
    assert!(body.get("scrapeOptions").is_none());

    search_with_endpoints(&ctx, "anything", &opts_p(SearchProvider::Brave), &endpoints)
        .await
        .unwrap();
    let brave_budget = search_provider_statuses(&state_dir).unwrap()["brave"]
        .budget
        .clone()
        .unwrap();
    assert_eq!(brave_budget.standing, BudgetStanding::Exhausted);
    assert_eq!(
        (brave_budget.remaining, brave_budget.limit),
        (Some(0), Some(2000))
    );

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
    assert!(firecrawl_budget.remaining.unwrap() <= 990);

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
            ..Default::default()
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

    std::env::set_var("SERPER_API_KEY", "s-key");
    // A numerical report alone establishes no billing class.
    assert!(!firecrawl_budget.free);
    declare_user_budget(&state_dir, "firecrawl", BudgetDeclaration::Paid(false)).unwrap();
    let free_only = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions {
            budget: Some(BudgetPolicy::FreeOnly),
            ..Default::default()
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
        &opts_p(SearchProvider::Serper),
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(pinned.provider, "serper");
    assert_eq!(
        search_provider_statuses(&state_dir).unwrap()["serper"]
            .budget
            .as_ref()
            .unwrap()
            .standing,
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

    let path = state_dir.join("search-state.json");
    let mut health: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let last = &mut health["brave"]["last_used_epoch_ms"];
    *last = last.as_u64().unwrap().checked_sub(60_000).unwrap().into();
    std::fs::write(path, serde_json::to_vec(&health).unwrap()).unwrap();
    assert_eq!(
        search_provider_statuses(&state_dir).unwrap()["brave"]
            .budget
            .as_ref()
            .unwrap()
            .standing,
        BudgetStanding::Exhausted
    );
    let ignored = search_with_endpoints(
        &ctx,
        "how does rust async work",
        &SearchOptions {
            budget: Some(BudgetPolicy::Ignore),
            ..Default::default()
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
        MockHttpResponse::json(200, r#"{"results":[{"title":"Mirror","url":"https://docs.example/api-copy/foo","content":"a"},{"title":"Reference","url":"https://docs.example/api/foo","content":"b"},{"title":"Second","url":"https://docs.example/api/bar","content":"c"}]}"#)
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
    let mut options = opts(SearchProvider::Searxng, 1);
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
    let (searx_base, searx_reqs, searx_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, r#"{"results":[]}"#)).await;
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, n| match n {
        0 => MockHttpResponse::json(200, SERPER_OK),
        1 => MockHttpResponse::json(200, r#"{"organic":[]}"#),
        _ => MockHttpResponse::json(500, r#"{"message":"down"}"#),
    })
    .await;
    let (ddg_base, ddg_reqs, ddg_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::html(500, "down")).await;
    let endpoints = ProviderEndpoints {
        serper_url: format!("{serper_base}/search"),
        ddg_url: format!("{ddg_base}/html/"),
        ..Default::default()
    };
    let _env = EnvGuard::new(&[("SEARXNG_URL", &searx_base), ("SERPER_API_KEY", "s-key")]);
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let options = SearchOptions {
        no_cache: true,
        ..opts(SearchProvider::Auto, 3)
    };

    let resp = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(resp.provider, "serper");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(
        resp.fallback_from,
        vec![FallbackEntry::new("searxng", FallbackReason::Empty)]
    );

    let resp = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(resp.provider, "serper");
    assert!(resp.results.is_empty());

    let resp = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(resp.provider, "searxng");
    assert!(resp.results.is_empty());
    assert_eq!(
        resp.fallback_from,
        vec![
            FallbackEntry::new("serper", FallbackReason::Error),
            FallbackEntry::new("duckduckgo", FallbackReason::Error)
        ]
    );
    assert_eq!(searx_reqs.lock().unwrap().len(), 3);
    assert_eq!(serper_reqs.lock().unwrap().len(), 3);
    assert_eq!(ddg_reqs.lock().unwrap().len(), 1);

    for srv in [searx_srv, serper_srv, ddg_srv] {
        srv.abort();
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
            "https://app.example.org/#/guide/b"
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

#[tokio::test]
async fn hung_providers_neither_exhaust_auto_nor_hold_back_federated() {
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let (hung_base, _, hung_srv) = spawn_hung_server().await;
    let (tavily_base, _, tavily_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, TAVILY_OK)).await;
    let endpoints = ProviderEndpoints {
        serper_url: format!("{hung_base}/search"),
        tavily_url: format!("{tavily_base}/search"),
        ..Default::default()
    };
    let _env = EnvGuard::new(&[("SERPER_API_KEY", "s-key"), ("TAVILY_API_KEY", "t-key")]);

    let ctx = test_ctx(state_guard.path().to_path_buf());
    let started = std::time::Instant::now();
    let resp = search_with_endpoints(
        &ctx,
        "rust async runtime",
        &SearchOptions {
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Federated, 3)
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

    let mut short_cfg = test_runtime_config(state_guard.path());
    short_cfg.timeout = Duration::from_secs(1);
    let short = RuntimeContext::new(short_cfg).unwrap();
    let started = std::time::Instant::now();
    let err = search_with_endpoints(
        &short,
        "\"ECONNRESET\" undici",
        &SearchOptions {
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Auto, 3)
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
    let (brave_base, _, brave_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, BRAVE_OK)).await;
    let endpoints = ProviderEndpoints {
        serper_url: format!("{serper_base}/search"),
        brave_url: format!("{brave_base}/web/search"),
        ..Default::default()
    };
    let _env = EnvGuard::new(&[("SERPER_API_KEY", "s-key"), ("BRAVE_API_KEY", "b-key")]);
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let options = SearchOptions {
        budget: Some(pleb::search::BudgetPolicy::Ignore),
        ..opts(SearchProvider::Auto, 3)
    };

    let first = search_with_endpoints(&ctx, "\"ECONNRESET\" undici", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(first.provider, "brave");
    let health = provider_health_summary(state_guard.path()).unwrap();
    assert_eq!(health["serper"].last_error_status, Some(402));
    assert!(health["serper"].cooldown_until_epoch_secs > 0);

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
            "results": [{
                "title": "\u{001b}[31mRust\u{001b}[0m \u{001b}]52;c;ZGF0YQ==\u{0007}Safety [31m\r\nSpoof",
                "url": "https://docs.example.org/rust\u{001b}]8;;evil\u{0007}",
                "description": "Body \u{001b}]52;c;ZGF0YQ==\u{0007}\u{009b}2Jwith \u{009d}0;spoof\u{009c}literal [31m text\u{0000}\u{007f}.",
                "extra_snippets": ["\u{001b}[32mExtra\u{001b}[0m snippet [31m\u{0007}", "\u{001b}]0;only-osc\u{0007}"],
                "page_age": "2026-05-01T00:00:00Z"
            }]
        }
    })
    .to_string();
    let (brave_base, _, brave_srv) =
        spawn_mock_server(move |_, _| MockHttpResponse::json(200, &payload)).await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..Default::default()
    };
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "b-key")]);
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let resp = search_with_endpoints(
        &ctx,
        "rust safety",
        &SearchOptions {
            extra_snippets: true,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Brave, 3)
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

    let (json, rendered, urls) = (
        serde_json::to_string(&resp).unwrap(),
        format_results(&resp),
        format_urls_only(&resp),
    );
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
    let payload = serde_json::json!({"web":{"results":[{"title":"Tokio Docs","url":"https://tokio.rs/docs","description":"Async runtime documentation."}]}}).to_string();
    let (brave_base, brave_reqs, brave_srv) =
        spawn_mock_server(move |_, _| MockHttpResponse::json(200, payload.clone())).await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "cache-test-key")]);
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_guard.path().to_path_buf());
    let options = opts(SearchProvider::Brave, 3);

    let first = search_with_endpoints(&ctx, "tokio runtime", &options, &endpoints)
        .await
        .unwrap();
    assert!(!first.cached);
    assert_eq!(first.provider, "brave");
    assert_eq!(brave_reqs.lock().unwrap().len(), 1);
    assert!(state_guard.join("search-cache").is_dir());

    let second = search_with_endpoints(&ctx, "  tokio runtime  ", &options, &endpoints)
        .await
        .unwrap();
    assert!(second.cached);
    assert_eq!(second.provider, "brave");
    assert_eq!(second.results, first.results);
    assert_eq!(brave_reqs.lock().unwrap().len(), 1);
    assert!(
        format_search_status_line(&second, 3).contains(" | Cached: true | "),
        "cached status line must advertise Cached: true"
    );

    let report =
        pleb::stats::query_stats(state_guard.path(), &pleb::stats::StatsQuery::default()).unwrap();
    let search_stats = report.search.as_ref().expect("search stats");
    assert_eq!(search_stats.queries.total, 2);
    assert_eq!(search_stats.queries.cached, 1);
    assert_eq!(search_stats.total_provider_requests, 1);
    let storage = report.storage.as_ref().expect("storage footprint");
    assert_eq!(storage.search_cache_entries, 1);
    assert!(storage.search_cache_bytes > 0);

    let third = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            no_cache: true,
            ..options.clone()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert!(!third.cached);
    assert_eq!(brave_reqs.lock().unwrap().len(), 2);

    {
        let _no_cache_env = EnvGuard::new(&[
            ("BRAVE_API_KEY", "cache-test-key"),
            ("PLEB_NO_SEARCH_CACHE", "1"),
        ]);
        let fourth = search_with_endpoints(&ctx, "tokio runtime", &options, &endpoints)
            .await
            .unwrap();
        assert!(!fourth.cached);
        assert_eq!(brave_reqs.lock().unwrap().len(), 3);
    }

    pleb::context::clear_state_dir(state_guard.path()).unwrap();
    assert!(!state_guard.join("search-cache").exists());
    brave_srv.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_search_http_pools_requests_and_blocks_cross_origin_redirects() {
    use pleb::daemon::{daemon_stop, run_daemon, DaemonRequest, PROTOCOL_VERSION};

    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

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

    let daemon_dir = state_dir.clone();
    let daemon_handle =
        tokio::spawn(async move { run_daemon(daemon_dir, Duration::from_secs(30), false).await });
    for _ in 0..50 {
        if pleb::daemon::daemon_ping(&state_dir).await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        pleb::daemon::daemon_ping(&state_dir)
            .await
            .expect("daemon should be ready")
            .protocol_version,
        PROTOCOL_VERSION
    );

    let tavily_payload = serde_json::json!({"results":[{"title":"Daemon Pooled Result","url":"https://example.org/pooled","content":"Returned over warm daemon HTTP pool."}]}).to_string();
    let (tavily_base, tavily_reqs, tavily_srv) = spawn_mock_server(move |req, _| {
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer daemon-tavily-secret")
        );
        MockHttpResponse::json(200, tavily_payload.clone())
    })
    .await;
    let evil_srv =
        MockHttpServer::spawn(|_| CommonHttpResponse::ok("application/json", "{}")).await;
    let evil_target = evil_srv.url("/steal");
    let redirect_srv =
        MockHttpServer::spawn(move |_| CommonHttpResponse::redirect("302 Found", &evil_target))
            .await;

    let _env = EnvGuard::new(&[
        ("TAVILY_API_KEY", "daemon-tavily-secret"),
        ("SERPER_API_KEY", "daemon-serper-secret"),
    ]);
    let endpoints = ProviderEndpoints {
        tavily_url: format!("{tavily_base}/search"),
        serper_url: redirect_srv.url("/search"),
        ..Default::default()
    };
    let mut cfg = test_runtime_config(&state_dir);
    cfg.use_daemon = true;
    cfg.daemon_executable = Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb")));
    let ctx = RuntimeContext::new(cfg).unwrap();

    let resp = search_with_endpoints(
        &ctx,
        "pooled query",
        &SearchOptions {
            no_cache: true,
            ..opts(SearchProvider::Tavily, 2)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "tavily");
    assert_eq!(resp.results[0].title, "Daemon Pooled Result");
    assert_eq!(tavily_reqs.lock().unwrap().len(), 1);
    assert_eq!(
        pleb::daemon::daemon_ping(&state_dir)
            .await
            .unwrap()
            .cronet_slots,
        0,
        "SearchHttp must not spin up Cronet slots"
    );

    let err = search_with_endpoints(
        &ctx,
        "redirect trap",
        &SearchOptions {
            no_cache: true,
            ..opts(SearchProvider::Serper, 2)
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
        evil_srv.hit_count(),
        0,
        "API key must never be sent to cross-origin redirect target"
    );

    tavily_srv.abort();
    assert!(daemon_stop(&state_dir).await.unwrap());
    let _ = daemon_handle.await;
}

#[tokio::test]
async fn typed_fallback_reasons_and_onboarding_coverage_and_zero_key_hint() {
    let _lock = ENV_LOCK.lock().await;
    let state = TempStateDir::new();

    let _empty_env = EnvGuard::new(&[]);
    let onboarding = pleb::search::search_onboarding(
        state.path(),
        &search_provider_statuses(state.path()).unwrap(),
    );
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
    let unrelated = TempStateDir::new();
    let future = br#"{"search_keys_declined":true,"new_policy":2}"#;
    let path = unrelated.write_file("onboarding.json", future);
    assert!(pleb::search::decline_search_keys(unrelated.path()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), future);
    assert!(pleb::search::zero_key_search_hint(unrelated.path()).is_none());
    pleb::search::decline_search_keys(state.path()).unwrap();
    assert!(pleb::search::zero_key_search_hint(state.path()).is_none());
    let declined = pleb::search::search_onboarding(
        state.path(),
        &search_provider_statuses(state.path()).unwrap(),
    );
    assert_eq!(
        declined.state,
        pleb::search::SearchOnboardingState::Declined
    );
    assert!(declined.next.is_none());
    drop(_empty_env);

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
    let configured = pleb::search::search_onboarding(
        state.path(),
        &search_provider_statuses(state.path()).unwrap(),
    );
    assert_eq!(
        configured.state,
        pleb::search::SearchOnboardingState::Configured
    );
    let cov = configured.coverage.expect("coverage present");
    assert!(cov.exact && cov.semantic && cov.unmetered);
    assert_eq!(pleb::search::zero_key_search_hint(state.path()), None);

    let ctx = test_ctx(state.path().to_path_buf());
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        tavily_url: format!("{tavily_base}/search"),
        ..Default::default()
    };
    let options = SearchOptions {
        mode: SearchMode::Exact,
        no_cache: true,
        ..opts(SearchProvider::Auto, 3)
    };
    let first = search_with_endpoints(&ctx, "\"exact symbol\"", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(first.provider, "tavily");
    assert_eq!(
        first.fallback_from,
        vec![
            FallbackEntry::new("searxng", FallbackReason::Empty),
            FallbackEntry::new("brave", FallbackReason::RateLimited)
        ]
    );

    let second = search_with_endpoints(&ctx, "\"exact symbol 2\"", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(second.provider, "tavily");
    assert_eq!(
        second.fallback_from,
        vec![
            FallbackEntry::new("brave", FallbackReason::Cooldown),
            FallbackEntry::new("searxng", FallbackReason::Empty)
        ]
    );

    for srv in [brave_srv, tavily_srv, searx_srv] {
        srv.abort();
    }
}

#[tokio::test]
async fn multi_site_exclude_site_after_date_and_site_dropped_results_uncached() {
    let _lock = ENV_LOCK.lock().await;
    let state = TempStateDir::new();

    assert!("2026-05-01".parse::<pleb::arguments::IsoDate>().is_ok());
    assert!("2026-02-29".parse::<pleb::arguments::IsoDate>().is_err());
    assert!("2024-02-29".parse::<pleb::arguments::IsoDate>().is_ok());
    assert!("2026/05/01".parse::<pleb::arguments::IsoDate>().is_err());
    assert!("not-a-date".parse::<pleb::arguments::IsoDate>().is_err());
    assert_eq!(
        build_effective_query("rust async", Some("docs.rs, https://rust-lang.org/")),
        "(site:docs.rs OR site:rust-lang.org) rust async"
    );

    let (tavily_base, tavily_reqs, tavily_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Allowed New","url":"https://docs.rs/tokio/latest","content":"ok","published_date":"2026-04-10"},{"title":"Allowed Undated","url":"https://rust-lang.org/learn","content":"ok2"},{"title":"Too Old","url":"https://docs.rs/tokio/old","content":"stale","published_date":"2025-01-01"},{"title":"Excluded Path","url":"https://docs.rs/blog/post","content":"skip","published_date":"2026-04-12"},{"title":"Excluded Host","url":"https://spam.example/x","content":"skip","published_date":"2026-04-12"},{"title":"Out Of Site","url":"https://other.example/y","content":"skip","published_date":"2026-04-12"}]}"#,
        )
    })
    .await;
    let (exa_base, exa_reqs, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(200, r#"{"results":[{"title":"Exa Hit","url":"https://docs.rs/crate","text":"body","publishedDate":"2026-05-01T00:00:00Z"}]}"#)
    })
    .await;
    let (serper_base, serper_reqs, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(200, r#"{"organic":[{"title":"Wrong Host","link":"https://wrong.example/a","snippet":"nope"},{"title":"Wrong Host 2","link":"https://wrong2.example/b","snippet":"nope"}]}"#)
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
            site: Some("docs.rs, rust-lang.org".into()),
            exclude_site: Some("spam.example, docs.rs/blog".into()),
            after: Some("2026-01-01".into()),
            no_cache: true,
            ..opts(SearchProvider::Tavily, 6)
        },
        &endpoints,
    )
    .await
    .unwrap();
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

    let _ = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            site: Some("docs.rs,rust-lang.org".into()),
            exclude_site: Some("quora.com".into()),
            after: Some("2026-03-15".into()),
            no_cache: true,
            ..opts(SearchProvider::Exa, 3)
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

    let serper_opts = SearchOptions {
        site: Some("docs.rs,rust-lang.org".into()),
        exclude_site: Some("spam.example".into()),
        after: Some("2026-02-01".into()),
        no_cache: false,
        ..opts(SearchProvider::Serper, 5)
    };
    let miss1 = search_with_endpoints(&ctx, "async traits", &serper_opts, &endpoints)
        .await
        .unwrap();
    assert!(miss1.results.is_empty());
    assert_eq!(miss1.site_dropped_results, 2);
    assert!(!miss1.cached);
    let q = serde_json::from_str::<serde_json::Value>(&serper_reqs.lock().unwrap()[0].body)
        .unwrap()["q"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(q.contains("(site:docs.rs OR site:rust-lang.org)"), "{q}");
    assert!(q.contains("-site:spam.example"), "{q}");
    assert!(q.contains("after:2026-02-01"), "{q}");

    let miss2 = search_with_endpoints(&ctx, "async traits", &serper_opts, &endpoints)
        .await
        .unwrap();
    assert!(!miss2.cached);
    assert_eq!(serper_reqs.lock().unwrap().len(), 2);

    for srv in [tavily_srv, exa_srv, serper_srv] {
        srv.abort();
    }
}

#[tokio::test]
async fn search_read_derives_focus_uses_auto_source_unscoped_supports_outline_and_keeps_failed_snippets(
) {
    use pleb::arguments::search::{SearchArguments, SearchReadPlan, DEFAULT_SEARCH_READ_BYTES};
    use pleb::fetch::BatchItemResult;
    use pleb::policy::SourceMode;
    use pleb::search::{execute_search_read_requests, prepare_search_read_requests};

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

    let outline_args: SearchArguments =
        serde_json::from_value(serde_json::json!({"query": "rust docs", "outline": true})).unwrap();
    assert_eq!(
        outline_args.validate().unwrap().read,
        Some(SearchReadPlan {
            max_bytes: DEFAULT_SEARCH_READ_BYTES,
            focus: None,
            outline: true,
            no_links: false
        })
    );
    let focus_args: SearchArguments =
        serde_json::from_value(serde_json::json!({"query": "rust docs", "focus": "async traits"}))
            .unwrap();
    assert_eq!(
        focus_args.validate().unwrap().read,
        Some(SearchReadPlan {
            max_bytes: DEFAULT_SEARCH_READ_BYTES,
            focus: Some("async traits".into()),
            outline: false,
            no_links: false
        })
    );
    for bad in [
        serde_json::json!({"query": "q", "focus": "topic", "limit": 11}),
        serde_json::json!({"query": "q", "focus": "topic", "urls_only": true}),
        serde_json::json!({"query": "q", "no_links": true}),
        serde_json::json!({"query": "q", "outline": true, "focus": "topic"}),
        serde_json::json!({"query": "q", "outline": true, "limit": 11}),
        serde_json::json!({"query": "q", "outline": true, "urls_only": true}),
    ] {
        assert!(
            serde_json::from_value::<SearchArguments>(bad.clone())
                .unwrap()
                .validate()
                .is_err(),
            "should reject {bad}"
        );
    }

    let state = TempStateDir::new();
    let ctx = test_ctx(state.path().to_path_buf());
    let hits = vec![SearchResult {
        published_date: Some("2026-04-01".into()),
        extra_snippets: vec!["Multi-threaded work-stealing scheduler.".into()],
        ..result_at(
            "https://docs.rs/tokio/latest/tokio/",
            "Tokio Docs",
            "Async runtime for Rust",
        )
    }];
    let plan = |max_bytes, focus, outline, no_links| SearchReadPlan {
        max_bytes,
        focus,
        outline,
        no_links,
    };

    let unscoped = prepare_search_read_requests(
        &ctx,
        &hits,
        "site:docs.rs tokio spawn",
        Vec::new(),
        &plan(3000, None, false, true),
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
        &plan(2000, Some("custom focus".into()), false, false),
    )
    .unwrap();
    let scoped_opts = scoped.requests[0].options();
    assert_eq!(scoped_opts.source, SourceMode::Literal);
    assert!(scoped_opts.no_cache);
    assert_eq!(scoped_opts.search_site, vec!["docs.rs", "rust-lang.org"]);
    assert_eq!(scoped_opts.extract.focus.as_deref(), Some("custom focus"));

    let outlined = prepare_search_read_requests(
        &ctx,
        &hits,
        "tokio runtime",
        Vec::new(),
        &plan(2000, None, true, false),
    )
    .unwrap();
    assert!(outlined.requests[0].options().extract.outline);
    assert_eq!(outlined.requests[0].options().extract.focus, None);
    assert_eq!(outlined.requests[0].options().extract.max_bytes, Some(2000));

    let mock_srv = MockHttpServer::spawn(|req| {
        if req.path.starts_with("/ok") {
            CommonHttpResponse::html("<html><head><title>Guide</title></head><body><main><h1>Intro</h1><p>Tokio spawn executes tasks concurrently.</p><h2>Details</h2><p>More details here.</p></main></body></html>")
        } else {
            CommonHttpResponse::build("403 Forbidden", "text/html; charset=utf-8", &[], b"<html><body>Forbidden</body></html>")
        }
    })
    .await;
    let mut loop_cfg = test_runtime_config(state.path());
    loop_cfg.allow_local_mcp_batch_for_tests = true;
    let loop_ctx = Arc::new(RuntimeContext::new(loop_cfg).unwrap());
    let live_hits = vec![
        result_at(&mock_srv.url("/ok"), "Guide", "Guide snippet"),
        SearchResult {
            published_date: Some("2026-04-02".into()),
            extra_snippets: vec!["Extra paid context".into()],
            ..result_at(
                &mock_srv.url("/blocked"),
                "Blocked Article",
                "Paid snippet preserved on 403",
            )
        },
    ];
    let prepared = prepare_search_read_requests(
        &loop_ctx,
        &live_hits,
        "tokio spawn",
        Vec::new(),
        &plan(2000, None, true, false),
    )
    .unwrap();
    let items = execute_search_read_requests(Arc::clone(&loop_ctx), prepared).await;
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
            assert!(!fallback.origin_verified);
        }
        BatchItemResult::Success(ok) => panic!("expected failure item, got: {ok:?}"),
    }
}

async fn spawn_delayed_mock_server<F>(
    delay: Duration,
    on_accept: Option<Arc<tokio::sync::Notify>>,
    start_gate: tokio::sync::watch::Receiver<bool>,
    handler: F,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
where
    F: Fn() -> MockHttpResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let handler = Arc::new(handler);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let hits_req = Arc::clone(&hits_srv);
            let handler_req = Arc::clone(&handler);
            let on_accept = on_accept.clone();
            let mut start_gate = start_gate.clone();
            tokio::spawn(async move {
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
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
                let header_str = String::from_utf8_lossy(&buf[..header_end]);
                let content_length: usize = header_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let n = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                }
                hits_req.fetch_add(1, Ordering::SeqCst);
                if let Some(notify) = on_accept {
                    notify.notify_one();
                }
                while !*start_gate.borrow_and_update() {
                    if start_gate.changed().await.is_err() {
                        return;
                    }
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let resp = handler_req();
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

    (format!("http://127.0.0.1:{}", addr.port()), hits, handle)
}

#[tokio::test]
async fn federated_grace_window_and_accounting_stay_deterministic_under_state_lock_delay() {
    use pleb::history::{
        list_history, update_history_config, HistoryConfigUpdate, HistoryMode, HistoryPayload,
        HistoryQueryFilter,
    };
    use pleb::stats::{query_stats, StatsQuery};

    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-det-key"),
        ("SERPER_API_KEY", "s-det-key"),
        ("EXA_API_KEY", "e-det-key"),
    ]);

    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        providers_used: Vec<String>,
        urls: Vec<String>,
        snippets: Vec<String>,
        fallback_from: Vec<FallbackEntry>,
        brave_month_requests: u32,
        serper_month_requests: u32,
        exa_cooldown: u64,
        exa_last_error: Option<u16>,
        brave_usage: (u64, u64, u64, u64),
        serper_usage: (u64, u64, u64, u64),
        exa_usage: (u64, u64, u64, u64),
        attempts: Vec<(String, String, Option<u16>, u64)>,
    }

    let mut snapshots = Vec::new();
    for hold_state_lock in [false, true] {
        let state_guard = TempStateDir::new();
        let state_dir = state_guard.path().to_path_buf();
        update_history_config(
            &state_dir,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                include_local: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

        let arrived = Arc::new(tokio::sync::Notify::new());
        let (start_tx, start_rx) = tokio::sync::watch::channel(false);
        let (brave_base, brave_hits, brave_srv) = spawn_delayed_mock_server(
            Duration::from_millis(10),
            Some(Arc::clone(&arrived)),
            start_rx.clone(),
            || {
                MockHttpResponse::json(
                    200,
                    r#"{"web":{"results":[
                        {"title":"Shared","url":"https://shared.example/doc","description":"short"},
                        {"title":"Brave Tie","url":"https://tie-brave.example/","description":"b"}
                    ]}}"#,
                )
            },
        )
        .await;
        let (serper_base, serper_hits, serper_srv) = spawn_delayed_mock_server(
            Duration::from_millis(150),
            Some(Arc::clone(&arrived)),
            start_rx.clone(),
            || {
                MockHttpResponse::json(
                    200,
                    r#"{"organic":[
                        {"title":"Shared","link":"https://shared.example/doc","snippet":"longer serper snippet"},
                        {"title":"Serper Tie","link":"https://tie-serper.example/","snippet":"s"}
                    ]}"#,
                )
            },
        )
        .await;
        // 400ms past the 1,500ms grace window; under the old coupled loop, holding
        // search-state.lock for 2,100ms delayed grace start so Exa wrongly joined fusion.
        let (exa_base, exa_hits, exa_srv) = spawn_delayed_mock_server(
            Duration::from_millis(1_900),
            Some(Arc::clone(&arrived)),
            start_rx,
            || {
                MockHttpResponse::json(
                    200,
                    r#"{"results":[{"title":"Late Exa","url":"https://late-exa.example/","highlights":["late"]}]}"#,
                )
            },
        )
        .await;

        let lock_path = state_dir.join("search-state.lock");
        let gate_hits = (
            Arc::clone(&brave_hits),
            Arc::clone(&serper_hits),
            Arc::clone(&exa_hits),
        );
        let gate_task = tokio::spawn(async move {
            loop {
                let notified = arrived.notified();
                if gate_hits.0.load(Ordering::SeqCst) > 0
                    && gate_hits.1.load(Ordering::SeqCst) > 0
                    && gate_hits.2.load(Ordering::SeqCst) > 0
                {
                    break;
                }
                notified.await;
            }
            let holder = if hold_state_lock {
                let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
                let handle = tokio::task::spawn_blocking(move || {
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(&lock_path)
                        .unwrap();
                    file.lock().unwrap();
                    let _ = acquired_tx.send(());
                    std::thread::sleep(Duration::from_millis(2_100));
                    drop(file);
                });
                acquired_rx.await.unwrap();
                Some(handle)
            } else {
                None
            };
            let _ = start_tx.send(true);
            if let Some(handle) = holder {
                handle.await.unwrap();
            }
        });

        let endpoints = ProviderEndpoints {
            brave_url: format!("{brave_base}/web/search"),
            serper_url: format!("{serper_base}/search"),
            exa_url: format!("{exa_base}/search"),
            ..Default::default()
        };
        let ctx = test_ctx(state_dir.clone());
        let resp = search_with_endpoints(
            &ctx,
            "deterministic federated",
            &SearchOptions {
                no_cache: true,
                budget: Some(pleb::search::BudgetPolicy::Ignore),
                ..opts(SearchProvider::Federated, 5)
            },
            &endpoints,
        )
        .await
        .unwrap();

        gate_task.await.unwrap();
        assert_eq!(brave_hits.load(Ordering::SeqCst), 1);
        assert_eq!(serper_hits.load(Ordering::SeqCst), 1);
        assert_eq!(exa_hits.load(Ordering::SeqCst), 1);

        let health = provider_health_summary(&state_dir).unwrap();
        let stats = query_stats(&state_dir, &StatsQuery::default()).unwrap();
        let providers = &stats.search.unwrap().providers;
        let usage_tuple = |name: &str| {
            let u = &providers[name].usage;
            (u.requests, u.succeeded, u.abandoned, u.credits)
        };
        let hist = list_history(
            &state_dir,
            &HistoryQueryFilter {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hist.records.len(), 1);
        let HistoryPayload::Search(receipt) = &hist.records[0].payload else {
            panic!("expected Search history receipt");
        };
        let attempts = receipt
            .attempts
            .iter()
            .map(|a| {
                (
                    a.provider.clone(),
                    a.outcome.clone(),
                    a.status_code,
                    a.estimated_credits,
                )
            })
            .collect();

        snapshots.push(Snapshot {
            providers_used: resp
                .providers_used
                .iter()
                .map(|p| (*p).to_string())
                .collect(),
            urls: resp.results.iter().map(|r| r.url.clone()).collect(),
            snippets: resp.results.iter().map(|r| r.snippet.clone()).collect(),
            fallback_from: resp.fallback_from,
            brave_month_requests: health["brave"].month_requests,
            serper_month_requests: health["serper"].month_requests,
            exa_cooldown: health["exa"].cooldown_until_epoch_secs,
            exa_last_error: health["exa"].last_error_status,
            brave_usage: usage_tuple("brave"),
            serper_usage: usage_tuple("serper"),
            exa_usage: usage_tuple("exa"),
            attempts,
        });

        for srv in [brave_srv, serper_srv, exa_srv] {
            srv.abort();
        }
    }

    let [baseline, delayed] = snapshots.try_into().ok().unwrap();
    assert_eq!(baseline.providers_used, vec!["brave", "serper"]);
    assert_eq!(
        baseline.urls,
        vec![
            "https://shared.example/doc",
            "https://tie-brave.example/",
            "https://tie-serper.example/",
        ]
    );
    assert_eq!(
        baseline.fallback_from,
        vec![FallbackEntry::new("exa", FallbackReason::TimedOut)]
    );
    assert_eq!(baseline.brave_month_requests, 1);
    assert_eq!(baseline.serper_month_requests, 1);
    assert_eq!(baseline.exa_cooldown, 0);
    assert_eq!(baseline.exa_last_error, None);
    assert_eq!(baseline.brave_usage, (1, 1, 0, 1));
    assert_eq!(baseline.serper_usage, (1, 1, 0, 1));
    assert_eq!(baseline.exa_usage, (1, 0, 1, 1));
    assert_eq!(
        baseline.attempts,
        vec![
            ("brave".to_string(), "succeeded".to_string(), Some(200), 1),
            ("serper".to_string(), "succeeded".to_string(), Some(200), 1),
            ("exa".to_string(), "abandoned".to_string(), None, 1),
        ]
    );
    assert_eq!(delayed, baseline);
}

#[tokio::test]
async fn corrupt_or_unreadable_budget_config_is_never_overwritten_on_exa_settlement() {
    use pleb::search::{
        declare_user_budget, read_budget_config_strict, set_saved_policy, AllowancePeriod,
        BudgetDeclaration, BudgetPolicy,
    };
    use std::os::unix::fs::PermissionsExt;

    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("EXA_API_KEY", "e-f01-key")]);
    let (exa_base, hits, exa_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"title":"Exa","url":"https://exa.example/doc","highlights":["h"]}]}"#,
        )
    })
    .await;
    let endpoints = ProviderEndpoints {
        exa_url: format!("{exa_base}/search"),
        ..Default::default()
    };

    // A missing ledger admits the same pinned request. Use its actual bytes
    // so that only the schema version or permissions vary between controls.
    let initial = TempStateDir::new();
    let initial_ctx = test_ctx(initial.path().to_path_buf());
    let options = SearchOptions {
        no_cache: true,
        ..opts(SearchProvider::Exa, 3)
    };
    search_with_endpoints(&initial_ctx, "f01 fresh", &options, &endpoints)
        .await
        .unwrap();
    assert_eq!(std::mem::take(&mut *hits.lock().unwrap()).len(), 1);
    let path = initial.path().join("search-credits.json");
    let original_bytes = std::fs::read(&path).unwrap();
    let mut future: serde_json::Value = serde_json::from_slice(&original_bytes).unwrap();
    future["version"] = (future["version"].as_u64().unwrap() + 1).into();
    let future_bytes = serde_json::to_vec(&future).unwrap();
    std::fs::write(&path, &future_bytes).unwrap();
    for budget in [None, Some(BudgetPolicy::Ignore)] {
        assert!(search_with_endpoints(
            &initial_ctx,
            "f01 future",
            &SearchOptions {
                budget,
                ..options.clone()
            },
            &endpoints,
        )
        .await
        .is_err());
        assert!(hits.lock().unwrap().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), future_bytes);
    }

    // Corrupt JSON bytes stay intact across search settlement and explicit mutations.
    let corrupt_dir = TempStateDir::new();
    let corrupt_path = corrupt_dir.path().join("search-credits.json");
    let corrupt_bytes = br#"{"policy":"free-only","providers":{"broken":"#;
    std::fs::write(&corrupt_path, corrupt_bytes).unwrap();
    let ctx = test_ctx(corrupt_dir.path().to_path_buf());

    assert!(read_budget_config_strict(corrupt_dir.path()).is_err());
    assert!(set_saved_policy(corrupt_dir.path(), BudgetPolicy::Balanced).is_err());
    assert!(declare_user_budget(
        corrupt_dir.path(),
        "exa",
        BudgetDeclaration::Allowance {
            credits: 50,
            period: AllowancePeriod::Monthly,
        },
    )
    .is_err());
    assert!(search_with_endpoints(
        &ctx,
        "f01 corrupt",
        &SearchOptions {
            no_cache: true,
            ..opts(SearchProvider::Exa, 3)
        },
        &endpoints,
    )
    .await
    .is_err());
    assert!(hits.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&corrupt_path).unwrap(), corrupt_bytes);

    // An unreadable ledger must fail before dispatch. Skip where the user can still read it.
    let unreadable_dir = TempStateDir::new();
    let unreadable_path = unreadable_dir.path().join("search-credits.json");
    std::fs::write(&unreadable_path, &original_bytes).unwrap();
    read_budget_config_strict(unreadable_dir.path()).unwrap();
    std::fs::set_permissions(&unreadable_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&unreadable_path).is_err() {
        let ctx2 = test_ctx(unreadable_dir.path().to_path_buf());
        assert!(
            search_with_endpoints(&ctx2, "f01 unreadable", &options, &endpoints)
                .await
                .is_err()
        );
        assert!(hits.lock().unwrap().is_empty());
    }
    std::fs::set_permissions(&unreadable_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read(&unreadable_path).unwrap(), original_bytes);

    exa_srv.abort();
}

#[tokio::test]
async fn out_of_order_exa_settlement_counts_both_spends() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("EXA_API_KEY", "e-f03-key")]);
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let req_num = Arc::new(AtomicUsize::new(0));
    let req_num_srv = Arc::clone(&req_num);
    let first_arrived = Arc::new(tokio::sync::Notify::new());
    let first_arrived_srv = Arc::clone(&first_arrived);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let idx = req_num_srv.fetch_add(1, Ordering::SeqCst);
            let arrived = Arc::clone(&first_arrived_srv);
            let mut gate = release_rx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if idx == 0 {
                    arrived.notify_one();
                    while !*gate.borrow_and_update() {
                        if gate.changed().await.is_err() {
                            return;
                        }
                    }
                }
                let body = r#"{"results":[{"title":"Exa","url":"https://exa.example/a","highlights":["h"]}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let endpoints = ProviderEndpoints {
        exa_url: format!("http://127.0.0.1:{}/search", addr.port()),
        ..Default::default()
    };
    let ctx = Arc::new(test_ctx(state_dir.clone()));

    let ctx_a = Arc::clone(&ctx);
    let ep_a = endpoints.clone();
    let task_a = tokio::spawn(async move {
        search_with_endpoints(
            &ctx_a,
            "exa-a",
            &SearchOptions {
                no_cache: true,
                ..opts(SearchProvider::Exa, 3)
            },
            &ep_a,
        )
        .await
        .unwrap()
    });
    first_arrived.notified().await;

    // B reserves seq 2 and settles before A (seq 1).
    search_with_endpoints(
        &ctx,
        "exa-b",
        &SearchOptions {
            no_cache: true,
            ..opts(SearchProvider::Exa, 3)
        },
        &endpoints,
    )
    .await
    .unwrap();
    let _ = release_tx.send(true);
    task_a.await.unwrap();

    let exa_health = &provider_health_summary(&state_dir).unwrap()["exa"];
    assert_eq!(exa_health.last_reservation_seq, 2);
    assert_eq!(exa_health.last_outcome_seq, 2);
    assert_eq!(
        pleb::search::read_user_budgets(&state_dir).unwrap()["exa"].spent,
        2
    );

    srv.abort();
}

#[tokio::test]
async fn cancelled_federated_search_settles_completed_provider_and_cancels_pending() {
    use pleb::stats::{query_stats, StatsQuery};

    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-f04-key"),
        ("SERPER_API_KEY", "s-f04-key"),
    ]);
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    let brave_done = Arc::new(tokio::sync::Notify::new());
    let brave_done_srv = Arc::clone(&brave_done);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let brave_addr = listener.local_addr().unwrap();
    let brave_srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"web":{"results":[{"title":"B","url":"https://brave.example/","description":"b"}]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
            brave_done_srv.notify_one();
        }
    });

    let (_serper_tx, serper_rx) = tokio::sync::watch::channel(false);
    let serper_arrived = Arc::new(tokio::sync::Notify::new());
    let (serper_base, serper_hits, serper_srv) = spawn_delayed_mock_server(
        Duration::from_secs(30),
        Some(Arc::clone(&serper_arrived)),
        serper_rx,
        || MockHttpResponse::json(200, SERPER_OK),
    )
    .await;

    let endpoints = ProviderEndpoints {
        brave_url: format!("http://127.0.0.1:{}/web/search", brave_addr.port()),
        serper_url: format!("{serper_base}/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let search_opts = SearchOptions {
        no_cache: true,
        budget: Some(pleb::search::BudgetPolicy::Ignore),
        ..opts(SearchProvider::Federated, 5)
    };
    let completed = {
        let fut = search_with_endpoints(&ctx, "f04 cancel", &search_opts, &endpoints);
        tokio::pin!(fut);

        let cancel_after_brave = async {
            brave_done.notified().await;
            serper_arrived.notified().await;
            tokio::time::sleep(Duration::from_millis(120)).await;
        };
        tokio::select! {
            _ = &mut fut => true,
            () = cancel_after_brave => false,
        }
        // `fut` is dropped here while Serper is still pending inside the grace window.
    };
    assert!(!completed, "expected search to still be waiting on Serper");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let stats = query_stats(&state_dir, &StatsQuery::default()).unwrap();
        let brave_ok = stats
            .search
            .as_ref()
            .and_then(|s| s.providers.get("brave"))
            .is_some_and(|p| p.usage.succeeded == 1 && p.usage.credits == 1);
        let state_ok = provider_health_summary(&state_dir)
            .ok()
            .and_then(|h| h.get("brave").cloned())
            .is_some_and(|e| e.last_outcome_seq == 1);
        if brave_ok && state_ok {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Brave settlement did not persist after cancellation"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(serper_hits.load(Ordering::SeqCst), 1);
    let stats = query_stats(&state_dir, &StatsQuery::default()).unwrap();
    let providers = &stats.search.unwrap().providers;
    assert_eq!(providers["brave"].usage.requests, 1);
    assert_eq!(providers["brave"].usage.succeeded, 1);
    assert_eq!(providers["brave"].usage.credits, 1);
    let serper_usage = providers.get("serper").map_or((0, 0, 0, 0), |p| {
        (
            p.usage.requests,
            p.usage.succeeded,
            p.usage.abandoned,
            p.usage.credits,
        )
    });
    assert_eq!(
        serper_usage,
        (0, 0, 0, 0),
        "cancelled pending Serper task must not record usage"
    );

    brave_srv.abort();
    serper_srv.abort();
}

#[tokio::test]
async fn federated_pacing_abandonment_before_dispatch_records_zero_credits() {
    use pleb::search::state::reserve_dispatch_with_seq_sync;
    use pleb::search::ConcreteProvider;
    use pleb::stats::{query_stats, StatsQuery};

    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-f05-key"),
        ("SERPER_API_KEY", "s-f05-key"),
    ]);
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    // Seed Brave's burst slot 2,200ms ahead (using millisecond precision) so the next
    // federated reservation hits the 2,500ms pacing cap (> 1,500ms FEDERATED_GRACE).
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let fps = std::collections::BTreeMap::from([(ConcreteProvider::Brave, "b-fp".to_string())]);
    reserve_dispatch_with_seq_sync(
        &state_dir,
        &[ConcreteProvider::Brave],
        &[],
        &fps,
        now_ms + 2_200,
        10_000,
    )
    .unwrap();

    let (brave_base, brave_hits, brave_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, BRAVE_OK)).await;
    let (serper_base, serper_hits, serper_srv) =
        spawn_mock_server(|_, _| MockHttpResponse::json(200, SERPER_OK)).await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        serper_url: format!("{serper_base}/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let resp = search_with_endpoints(
        &ctx,
        "f05 pacing abandonment",
        &SearchOptions {
            no_cache: true,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Federated, 5)
        },
        &endpoints,
    )
    .await
    .unwrap();

    assert_eq!(resp.providers_used, vec!["serper"]);
    assert!(resp
        .fallback_from
        .contains(&FallbackEntry::new("brave", FallbackReason::TimedOut)));
    assert_eq!(serper_hits.lock().unwrap().len(), 1);
    assert_eq!(brave_hits.lock().unwrap().len(), 0);

    let stats = query_stats(&state_dir, &StatsQuery::default()).unwrap();
    let providers = &stats.search.unwrap().providers;
    assert_eq!(providers["serper"].usage.requests, 1);
    assert_eq!(providers["serper"].usage.succeeded, 1);
    let brave_usage = providers.get("brave").map_or((0, 0, 0, 0), |p| {
        (
            p.usage.requests,
            p.usage.succeeded,
            p.usage.abandoned,
            p.usage.credits,
        )
    });
    assert_eq!(
        brave_usage,
        (0, 0, 0, 0),
        "Brave abandoned during pacing sleep must not charge requests or credits"
    );

    brave_srv.abort();
    serper_srv.abort();
}

#[tokio::test]
async fn clear_search_state_blocks_inflight_pre_clear_cache_and_health_writes() {
    use pleb::search::state::reserve_dispatch_with_seq_sync;
    use pleb::search::ConcreteProvider;

    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("BRAVE_API_KEY", "b-f06-key")]);
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    let arrived = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let (brave_base, brave_hits, brave_srv) = spawn_delayed_mock_server(
        Duration::ZERO,
        Some(Arc::clone(&arrived)),
        release_rx,
        || MockHttpResponse::json(200, BRAVE_OK),
    )
    .await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        ..Default::default()
    };
    let ctx = Arc::new(test_ctx(state_dir.clone()));

    let ctx_c = Arc::clone(&ctx);
    let ep_c = endpoints.clone();
    let inflight = tokio::spawn(async move {
        search_with_endpoints(&ctx_c, "f06 stale", &opts(SearchProvider::Brave, 3), &ep_c)
            .await
            .unwrap()
    });
    arrived.notified().await;

    // Clear search state (bumping search-state.gen) and establish a new gen-1 reservation.
    clear_search_state(&state_dir).unwrap();
    let fps = std::collections::BTreeMap::from([(ConcreteProvider::Brave, "new-fp".to_string())]);
    reserve_dispatch_with_seq_sync(
        &state_dir,
        &[ConcreteProvider::Brave],
        &[],
        &fps,
        now_secs() * 1_000,
        10_000,
    )
    .unwrap();

    let _ = release_tx.send(true);
    let _ = inflight.await.unwrap();
    assert_eq!(brave_hits.load(Ordering::SeqCst), 1);

    let brave_health = &provider_health_summary(&state_dir).unwrap()["brave"];
    assert_eq!(brave_health.key_fingerprint.as_deref(), Some("new-fp"));
    assert_eq!(brave_health.last_reservation_seq, 1);
    assert_eq!(brave_health.last_outcome_seq, 0);
    assert!(
        !state_dir.join("search-cache").exists(),
        "pre-clear search must not repopulate cleared search-cache"
    );

    brave_srv.abort();
}

#[tokio::test]
async fn late_usage_refresh_after_key_rotation_preserves_new_key_state() {
    use pleb::search::UsageEndpoints;

    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let search_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tavily_addr = search_listener.local_addr().unwrap();
    let search_gate = release_rx.clone();
    let first_search_arrived = Arc::new(tokio::sync::Notify::new());
    let first_search_arrived_srv = Arc::clone(&first_search_arrived);
    let tavily_srv = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = search_listener.accept().await else {
                break;
            };
            let mut gate = search_gate.clone();
            let arrived = Arc::clone(&first_search_arrived_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if req.contains("t-key-a") {
                    arrived.notify_one();
                    // Hold search A until key A's delayed usage response is released so
                    // REFRESH_GRACE cannot time out and swallow the late Reported outcome.
                    while !*gate.borrow_and_update() {
                        if gate.changed().await.is_err() {
                            return;
                        }
                    }
                }
                let body = TAVILY_OK;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let usage_addr = listener.local_addr().unwrap();
    let first_usage_arrived = Arc::new(tokio::sync::Notify::new());
    let first_usage_arrived_srv = Arc::clone(&first_usage_arrived);
    let key_a_usage_sent = Arc::new(AtomicUsize::new(0));
    let key_a_usage_sent_srv = Arc::clone(&key_a_usage_sent);
    let usage_srv = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let arrived = Arc::clone(&first_usage_arrived_srv);
            let sent = Arc::clone(&key_a_usage_sent_srv);
            let mut gate = release_rx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let is_key_a = req.contains("bearer t-key-a");
                if is_key_a {
                    arrived.notify_one();
                    while !*gate.borrow_and_update() {
                        if gate.changed().await.is_err() {
                            return;
                        }
                    }
                }
                let body = if is_key_a {
                    r#"{"account":{"plan_usage":950,"plan_limit":1000},"key":{"usage":3,"limit":null}}"#
                } else {
                    r#"{"account":{"plan_usage":10,"plan_limit":1000},"key":{"usage":3,"limit":null}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
                if is_key_a {
                    sent.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });

    let endpoints = ProviderEndpoints {
        tavily_url: format!("http://127.0.0.1:{}/search", tavily_addr.port()),
        usage: Some(UsageEndpoints {
            tavily_url: format!("http://127.0.0.1:{}/usage", usage_addr.port()),
            firecrawl_url: format!("http://127.0.0.1:{}/unused", usage_addr.port()),
        }),
        ..Default::default()
    };
    let ctx = Arc::new(test_ctx(state_dir.clone()));

    let _env_a = EnvGuard::new(&[("TAVILY_API_KEY", "t-key-a")]);
    let ctx_a = Arc::clone(&ctx);
    let ep_a = endpoints.clone();
    let search_a = tokio::spawn(async move {
        search_with_endpoints(
            &ctx_a,
            "f07 key a",
            &SearchOptions {
                no_cache: true,
                ..opts(SearchProvider::Auto, 3)
            },
            &ep_a,
        )
        .await
        .unwrap()
    });
    // Rotating during pacing would invalidate the old identity before admission.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            first_usage_arrived.notified(),
            first_search_arrived.notified()
        );
    })
    .await
    .expect("key A must dispatch both requests before the rotation");
    drop(_env_a);

    // Rotate to key B and complete a search + usage refresh recording B's report (990 remaining).
    let _env_b = EnvGuard::new(&[("TAVILY_API_KEY", "t-key-b")]);
    search_with_endpoints(
        &ctx,
        "f07 key b",
        &SearchOptions {
            no_cache: true,
            ..opts(SearchProvider::Auto, 3)
        },
        &endpoints,
    )
    .await
    .unwrap();
    let b_entry = &provider_health_summary(&state_dir).unwrap()["tavily"];
    let b_fp = b_entry.key_fingerprint.clone().unwrap();
    let b_remaining = b_entry.budget.as_ref().unwrap().remaining;
    assert!(
        matches!(b_remaining, 989 | 990),
        "expected key B remaining budget near 990 (reported 990 minus search cost 1), got {b_remaining}"
    );

    // Release key A's delayed usage response; it must not restore key A or overwrite key B.
    let _ = release_tx.send(true);
    let _ = search_a.await.unwrap();
    assert_eq!(key_a_usage_sent.load(Ordering::SeqCst), 1);

    let tavily = &provider_health_summary(&state_dir).unwrap()["tavily"];
    assert_eq!(tavily.key_fingerprint.as_deref(), Some(b_fp.as_str()));
    assert_eq!(tavily.budget.as_ref().unwrap().remaining, b_remaining);

    tavily_srv.abort();
    usage_srv.abort();
}

#[tokio::test]
async fn federated_search_read_mode_preserves_distinct_guide_destinations() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[
        ("BRAVE_API_KEY", "b-f08-key"),
        ("SERPER_API_KEY", "s-f08-key"),
    ]);

    let (brave_base, _, brave_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"web":{"results":[
                {"title":"Guide","url":"https://example.org/guide","description":"no slash"},
                {"title":"Guide Frag","url":"https://example.org/guide#intro","description":"frag"},
                {"title":"Guide Top","url":"https://example.org/guide#top","description":"landmark"}
            ]}}"#,
        )
    })
    .await;
    let (serper_base, _, serper_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"organic":[
                {"title":"Guide Dir","link":"https://example.org/guide/","snippet":"with slash"},
                {"title":"Guide Mobile","link":"https://m.example.org/guide","snippet":"mobile"}
            ]}"#,
        )
    })
    .await;
    let endpoints = ProviderEndpoints {
        brave_url: format!("{brave_base}/web/search"),
        serper_url: format!("{serper_base}/search"),
        ..Default::default()
    };

    let read_dir = TempStateDir::new();
    let read_ctx = test_ctx(read_dir.path().to_path_buf());
    let read_resp = search_with_endpoints(
        &read_ctx,
        "guide",
        &SearchOptions {
            no_cache: true,
            read_results: true,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Federated, 10)
        },
        &endpoints,
    )
    .await
    .unwrap();
    let read_urls: std::collections::HashSet<&str> =
        read_resp.results.iter().map(|r| r.url.as_str()).collect();
    // Valid `#intro` anchor survives alongside distinct guide destinations; landmark `#top` collapses.
    assert_eq!(read_urls.len(), 4);
    assert!(read_urls.contains("https://example.org/guide"));
    assert!(read_urls.contains("https://example.org/guide#intro"));
    assert!(read_urls.contains("https://example.org/guide/"));
    assert!(read_urls.contains("https://m.example.org/guide"));

    // Ordinary search keeps canonical deduplication across trailing slash / m. aliases.
    let ordinary_dir = TempStateDir::new();
    let ordinary_ctx = test_ctx(ordinary_dir.path().to_path_buf());
    let ordinary_resp = search_with_endpoints(
        &ordinary_ctx,
        "guide",
        &SearchOptions {
            no_cache: true,
            read_results: false,
            budget: Some(pleb::search::BudgetPolicy::Ignore),
            ..opts(SearchProvider::Federated, 10)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(ordinary_resp.results.len(), 1);

    brave_srv.abort();
    serper_srv.abort();
}

#[tokio::test]
async fn one_credit_across_processes_and_automatic_surfaces() {
    use pleb::search::{set_saved_policy, BudgetPolicy};
    use pleb::surface::CallerSurface;
    const CHILD: &str = "PLEB_TEST_SEARCH_ATTEMPT";
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("EXA_API_KEY", "only-local-test-key")]);
    if let Ok(input) = std::env::var(CHILD) {
        let (dir, port, ddg, mcp): (PathBuf, u16, u16, bool) =
            serde_json::from_str(&input).unwrap();
        assert!(
            dir.starts_with("/tmp")
                && dir
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("pleb-t-")
        );
        let mut cfg = test_runtime_config(&dir);
        cfg.caller_surface = if mcp {
            CallerSurface::Mcp
        } else {
            CallerSurface::Cli
        };
        let ctx = RuntimeContext::new(cfg).unwrap();
        let endpoints = ProviderEndpoints {
            exa_url: format!("http://127.0.0.1:{port}/exa"),
            ddg_url: format!("http://127.0.0.1:{ddg}/ddg"),
            ..Default::default()
        };
        let ready = dir.join(if mcp { "mcp" } else { "cli" });
        std::fs::write(ready, []).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !dir.join("go").exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let options = SearchOptions {
            provider: if mcp {
                SearchProvider::Federated
            } else {
                SearchProvider::Auto
            },
            no_cache: true,
            ..Default::default()
        };
        let outcome =
            match search_with_endpoints(&ctx, "one credit left", &options, &endpoints).await {
                Ok(hit) => {
                    assert_eq!(hit.results[0].url, "https://local.example/a");
                    "hit"
                }
                Err(_) => "refused",
            };
        std::fs::write(dir.join(if mcp { "mcp.out" } else { "cli.out" }), outcome).unwrap();
        return;
    }
    for policy in [BudgetPolicy::Balanced, BudgetPolicy::FreeOnly] {
        let state = TempStateDir::new();
        let out = common::PlebCmd::new(state.path())
            .args(["auth", "budget", "exa", "--once", "1", "--free"])
            .output_async()
            .await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        set_saved_policy(state.path(), policy).unwrap();
        let (url, requests, srv) = spawn_mock_server(|_,_| MockHttpResponse::json(200,
            r#"{"results":[{"title":"A","url":"https://local.example/a","highlights":["hit"]}]}"#)).await;
        let (ddg, _, ddg_srv) = spawn_mock_server(|_, _| MockHttpResponse::json(503, "{}")).await;
        let port = |url: &str| url.rsplit(':').next().unwrap().parse::<u16>().unwrap();
        let participant = |mcp: bool| {
            let input =
                serde_json::to_string(&(state.path(), port(&url), port(&ddg), mcp)).unwrap();
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "one_credit_across_processes_and_automatic_surfaces",
                ])
                .env(CHILD, input)
                .env("PLEB_HOME", state.path())
                .env("PLEB_NO_HOME_CEF", "1")
                .env("PLEB_NO_KEYCHAIN", "1")
                .kill_on_drop(true)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let cli = participant(false);
        let mcp = participant(true);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !state.join("cli").exists() || !state.join("mcp").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        state.write_file("go", []);
        let (cli, mcp) = tokio::join!(cli.wait_with_output(), mcp.wait_with_output());
        for out in [cli.unwrap(), mcp.unwrap()] {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        let mut outcomes =
            ["mcp.out", "cli.out"].map(|name| std::fs::read_to_string(state.join(name)).unwrap());
        outcomes.sort();
        assert_eq!(outcomes, ["hit", "refused"], "{policy:?}");
        assert_eq!(requests.lock().unwrap().len(), 1, "{policy:?}");
        let status = search_provider_statuses(state.path()).unwrap()["exa"]
            .budget
            .clone()
            .unwrap();
        assert_eq!(
            (status.remaining, status.spent, status.reserved),
            (Some(0), 1, 0)
        );
        srv.abort();
        ddg_srv.abort();
    }
}

#[tokio::test]
async fn cancellation_only_releases_before_a_possible_provider_or_ipc_write() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("EXA_API_KEY", "cancel-key")]);
    for (daemon, sent) in [(false, false), (true, false), (true, true)] {
        let state = TempStateDir::new();
        let dir = state.path();
        let out = common::PlebCmd::new(dir)
            .args(["auth", "budget", "exa", "--once", "1", "--free"])
            .output_async()
            .await;
        assert!(out.status.success());
        let election =
            std::fs::File::open(state.write_private_file("daemon.start.lock", [])).unwrap();
        election.try_lock().unwrap();
        let ipc =
            sent.then(|| tokio::net::UnixListener::bind(pleb::daemon::socket_path(dir)).unwrap());
        let tls = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoints = ProviderEndpoints {
            exa_url: format!("https://{}/exa", tls.local_addr().unwrap()),
            ..Default::default()
        };
        let mut cfg = test_runtime_config(dir);
        cfg.use_daemon = daemon;
        cfg.daemon_executable = Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb")));
        let ctx = RuntimeContext::new(cfg).unwrap();
        let pending = tokio::spawn(async move {
            search_with_endpoints(
                &ctx,
                "cancel before dispatch",
                &opts_p(SearchProvider::Exa),
                &endpoints,
            )
            .await
        });
        let balance = || {
            search_provider_statuses(dir).unwrap()["exa"]
                .budget
                .clone()
                .unwrap()
        };
        let held = tokio::time::timeout(Duration::from_secs(3), async {
            if let Some(ipc) = &ipc {
                let (mut peer, _) = ipc.accept().await.unwrap();
                assert_eq!(peer.read_u8().await.unwrap(), b'{');
                (Some(peer), None)
            } else if daemon {
                while balance().reserved != 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                // No daemon can be elected while we hold the startup lock.
                tokio::time::sleep(Duration::from_millis(50)).await;
                (None, None)
            } else {
                let (mut peer, _) = tls.accept().await.unwrap();
                assert_eq!(peer.read_u8().await.unwrap(), 22, "expected TLS handshake");
                (None, Some(peer))
            }
        })
        .await
        .unwrap();
        assert_eq!(balance().reserved, 1);
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        drop(held);
        // Settlement is a tracked blocking operation. Wait for the lease
        // to drain so an early observation cannot pass the negative case.
        let activity = std::fs::File::open(state.join("search-attempts-exa.lock")).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while activity.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let view = balance();
        assert_eq!(
            (view.remaining, view.spent, view.reserved),
            (Some(u64::from(!sent)), 0, u64::from(sent)),
            "daemon={daemon} sent={sent}"
        );
    }
}

#[tokio::test]
async fn cancelled_transmission_stays_pending_across_clear_and_cli_restart() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("EXA_API_KEY", "pending-key")]);
    let state = TempStateDir::new();
    let dir = state.path();
    // Start with a pre-v2 declaration and activate it with the real CLI.
    state.write_private_file("search-budgets.json",
        r#"{"policy":"free-only","providers":{"exa":{"allowance":1,"period":"once","paid":false,"spent":0,"declared_at_epoch_secs":22,"spent_period_key":"once:22"}}}"#);
    let migrate =
        || common::PlebCmd::new(dir).args(["session", "migrate", "--writers-drained", "--json"]);
    assert!(migrate().output_async().await.status.success());
    let free = common::PlebCmd::new(dir)
        .args(["auth", "budget", "exa", "--free"])
        .output_async()
        .await;
    assert!(
        free.status.success(),
        "{}",
        String::from_utf8_lossy(&free.stderr)
    );
    let (url, hits, server) = spawn_hung_server().await;
    let (ddg, _, ddg_server) = spawn_mock_server(|_, _| MockHttpResponse::json(503, "{}")).await;
    let endpoints = ProviderEndpoints {
        ddg_url: format!("{ddg}/ddg"),
        exa_url: url,
        ..Default::default()
    };
    let ctx = test_ctx(dir.to_owned());
    let req = endpoints.clone();
    let pending = tokio::spawn(async move {
        let _ = search_with_endpoints(
            &ctx,
            "charge pending",
            &opts_p(SearchProvider::Federated),
            &req,
        )
        .await;
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while hits.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The state lock is free while a provider request is awaiting its
    // result. An operator's flag alone cannot drain that active call.
    let ledger = state.join("search-credits.json");
    let reserved = std::fs::read(&ledger).unwrap();
    let busy = migrate().output_async().await;
    assert!(!busy.status.success());
    assert!(String::from_utf8_lossy(&busy.stderr).contains("metered request is active"));
    assert_eq!(std::fs::read(&ledger).unwrap(), reserved);
    pending.abort();
    let _ = pending.await;
    let clear = common::PlebCmd::new(dir)
        .args(["session", "clear"])
        .output_async()
        .await;
    assert!(
        clear.status.success(),
        "{}",
        String::from_utf8_lossy(&clear.stderr)
    );
    for _ in 0..2 {
        let again = migrate().output_async().await;
        assert!(
            again.status.success(),
            "{}",
            String::from_utf8_lossy(&again.stderr)
        );
        assert_eq!(std::fs::read(&ledger).unwrap(), reserved);
    }
    // A previous client writing its own format after the cutover has no
    // handle to the live ledger. Refuse to continue with two active versions.
    let conflict = state.write_private_file("search-budgets.json", br#"{"providers":{}}"#);
    assert!(!migrate().output_async().await.status.success());
    assert_eq!(std::fs::read(&ledger).unwrap(), reserved);
    assert_eq!(std::fs::read(&conflict).unwrap(), br#"{"providers":{}}"#);
    std::fs::rename(conflict, state.join("quarantined")).unwrap();
    assert!(migrate().output_async().await.status.success());
    let inspect = common::PlebCmd::new(dir)
        .args(["auth", "budget", "exa", "--pending", "--json"])
        .output_async()
        .await;
    assert!(
        inspect.status.success(),
        "{}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let listing: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(listing["pending"].as_array().unwrap().len(), 1);
    assert!(!listing.to_string().contains("pending-key"));
    assert!(!listing.to_string().contains("fingerprint"));
    let id = listing["pending"][0]["id"].as_u64().unwrap().to_string();
    let status = search_provider_statuses(dir).unwrap()["exa"]
        .budget
        .clone()
        .unwrap();
    assert_eq!(
        (status.remaining, status.spent, status.reserved),
        (Some(0), 0, 1)
    );
    let reopened = test_ctx(dir.to_owned());
    let _ = search_with_endpoints(
        &reopened,
        "charge denied",
        &opts_p(SearchProvider::Federated),
        &endpoints,
    )
    .await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let correction = || {
        common::PlebCmd::new(dir).args(["auth", "budget", "exa", "--resolve", &id, "--uncharged"])
    };
    assert!(correction().output_async().await.status.success());
    assert!(!correction().output_async().await.status.success());
    let status = search_provider_statuses(dir).unwrap()["exa"]
        .budget
        .clone()
        .unwrap();
    assert_eq!(
        (status.remaining, status.spent, status.reserved),
        (Some(1), 0, 0)
    );
    server.abort();
    ddg_server.abort();
}

#[tokio::test]
async fn parallel_search_request_mapping_excerpts_and_budget_routing() {
    use pleb::search::{
        AllowancePeriod, BudgetDeclaration, BudgetPolicy, BudgetSource, BudgetStanding,
    };
    let _lock = ENV_LOCK.lock().await;
    let state_guard = TempStateDir::new();
    let state_dir = state_guard.path().to_path_buf();

    let (parallel_base, parallel_reqs, parallel_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{
                "search_id": "search_abc",
                "session_id": "session_abc",
                "results": [
                    {
                        "url": "https://docs.rs/tokio/latest/tokio/",
                        "title": "Tokio Runtime",
                        "publish_date": "2026-07-15",
                        "excerpts": [
                            "Tokio is an asynchronous runtime for Rust.",
                            "Tasks are scheduled onto a multi-threaded work-stealing executor."
                        ]
                    }
                ]
            }"#,
        )
    })
    .await;
    let (ddg_base, _, ddg_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::html(
            200,
            r#"<html><body><div class="result__body"><a class="result__a" href="https://example.org/ddg">DDG Fallback</a><div class="result__snippet">Fallback</div></div></body></html>"#,
        )
    })
    .await;

    let endpoints = ProviderEndpoints {
        parallel_url: format!("{parallel_base}/v1/search"),
        ddg_url: format!("{ddg_base}/html/"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir.clone());
    let _env = EnvGuard::new(&[("PARALLEL_API_KEY", "p-test-key")]);

    // 1. Explicit Parallel request maps x-api-key, fast mode, source_policy (with path prefix),
    //    after_date, max_results, and parses excerpts + publish_date without duplicating objective.
    let resp = search_with_endpoints(
        &ctx,
        "tokio runtime",
        &SearchOptions {
            site: Some("docs.rs/tokio".to_string()),
            exclude_site: Some("reddit.com".to_string()),
            after: Some("2026-01-01".to_string()),
            extra_snippets: true,
            ..opts(SearchProvider::Parallel, 5)
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(resp.provider, "parallel");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].title, "Tokio Runtime");
    assert_eq!(
        resp.results[0].published_date.as_deref(),
        Some("2026-07-15")
    );
    assert_eq!(
        resp.results[0].snippet,
        "Tokio is an asynchronous runtime for Rust."
    );
    assert_eq!(
        resp.results[0].extra_snippets,
        vec!["Tasks are scheduled onto a multi-threaded work-stealing executor."]
    );

    let req = parallel_reqs.lock().unwrap()[0].clone();
    assert_eq!(req.method, "POST");
    assert_eq!(req.target, "/v1/search");
    assert_eq!(
        req.headers.get("x-api-key").map(String::as_str),
        Some("p-test-key")
    );
    let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(body["mode"], "fast");
    assert_eq!(body["search_queries"], serde_json::json!(["tokio runtime"]));
    assert!(body.get("objective").is_none());
    assert_eq!(body["advanced_settings"]["max_results"], 10);
    assert_eq!(
        body["advanced_settings"]["source_policy"]["include_domains"],
        serde_json::json!(["docs.rs/tokio"])
    );
    assert_eq!(
        body["advanced_settings"]["source_policy"]["exclude_domains"],
        serde_json::json!(["reddit.com"])
    );
    assert_eq!(
        body["advanced_settings"]["source_policy"]["after_date"],
        "2026-01-01"
    );

    // 2. Default monthly budget ($5 = 5,000 credits) decrements locally and stays ineligible for free-only.
    let status = search_provider_statuses(&state_dir).unwrap()["parallel"]
        .budget
        .clone()
        .unwrap();
    assert_eq!(status.standing, BudgetStanding::Unknown);
    assert_eq!(status.source, Some(BudgetSource::Default));
    assert_eq!(
        (status.limit, status.remaining, status.spent),
        (Some(5_000), Some(4_999), 1)
    );
    assert!(!status.balance_known);

    let free_before = search_with_endpoints(
        &ctx,
        "undeclared parallel query",
        &SearchOptions {
            budget: Some(BudgetPolicy::FreeOnly),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(free_before.provider, "duckduckgo");
    assert!(free_before
        .fallback_from
        .contains(&FallbackEntry::new("parallel", FallbackReason::Exhausted)));

    // 3. Declaring the $20 one-time free signup grant (20,000 credits) enables free-only;
    //    limit=15 is estimated at 1 + 5 = 6 credits.
    pleb::search::declare_user_budgets(
        &state_dir,
        "parallel",
        &[
            BudgetDeclaration::Allowance {
                credits: 20_000,
                period: AllowancePeriod::Once,
            },
            BudgetDeclaration::Paid(false),
        ],
    )
    .unwrap();
    let free_after = search_with_endpoints(
        &ctx,
        "declared parallel query",
        &SearchOptions {
            limit: "15".parse().unwrap(),
            budget: Some(BudgetPolicy::FreeOnly),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(free_after.provider, "parallel");
    assert_eq!(free_after.estimated_credits, Some(6));
    assert_eq!(
        free_after.surcharge_warning.as_deref(),
        Some("limit=15 estimated at 6 Parallel credits (limit<=10 estimated at 1)")
    );
    let after_status = search_provider_statuses(&state_dir).unwrap()["parallel"]
        .budget
        .clone()
        .unwrap();
    assert_eq!(
        (
            after_status.limit,
            after_status.remaining,
            after_status.spent,
            after_status.free
        ),
        (Some(20_000), Some(19_994), 6, true)
    );

    // 4. Cached replay of the same limit=15 query reports estimated_credits: 0 with no surcharge warning.
    let cached_after = search_with_endpoints(
        &ctx,
        "declared parallel query",
        &SearchOptions {
            limit: "15".parse().unwrap(),
            budget: Some(BudgetPolicy::FreeOnly),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert!(cached_after.cached);
    assert_eq!(cached_after.estimated_credits, Some(0));
    assert_eq!(cached_after.surcharge_warning, None);
    let cached_json = serde_json::to_value(&cached_after).unwrap();
    assert_eq!(cached_json["estimated_credits"], 0);
    assert!(cached_json.get("surcharge_warning").is_none());

    parallel_srv.abort();
    ddg_srv.abort();
}

#[tokio::test]
async fn parallel_mode_credit_calculation_covers_fast_basic_and_advanced() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TempStateDir::new();
    let state_dir = dir.path().to_path_buf();
    let (parallel_base, _reqs, parallel_srv) = spawn_mock_server(|_, _| {
        MockHttpResponse::json(
            200,
            r#"{"results":[{"url":"https://example.com/p","title":"P","excerpts":["ok"]}]}"#,
        )
    })
    .await;
    let endpoints = ProviderEndpoints {
        parallel_url: format!("{parallel_base}/v1/search"),
        ..Default::default()
    };
    let ctx = test_ctx(state_dir);

    for (mode, limit_10_credits, limit_15_credits, expected_warning) in [
        (
            "fast",
            1,
            6,
            "limit=15 estimated at 6 Parallel credits (limit<=10 estimated at 1)",
        ),
        (
            "basic",
            5,
            10,
            "limit=15 estimated at 10 Parallel credits (limit<=10 estimated at 5)",
        ),
        (
            "advanced",
            5,
            10,
            "limit=15 estimated at 10 Parallel credits (limit<=10 estimated at 5)",
        ),
    ] {
        let _env = EnvGuard::new(&[
            ("PARALLEL_API_KEY", "p-mode-key"),
            ("PLEB_PARALLEL_MODE", mode),
        ]);
        let r10 = search_with_endpoints(
            &ctx,
            &format!("mode {mode} 10"),
            &SearchOptions {
                no_cache: true,
                ..opts(SearchProvider::Parallel, 10)
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(r10.estimated_credits, Some(limit_10_credits), "{mode} l=10");
        assert_eq!(r10.surcharge_warning, None, "{mode} l=10");

        let r15 = search_with_endpoints(
            &ctx,
            &format!("mode {mode} 15"),
            &SearchOptions {
                no_cache: true,
                ..opts(SearchProvider::Parallel, 15)
            },
            &endpoints,
        )
        .await
        .unwrap();
        assert_eq!(r15.estimated_credits, Some(limit_15_credits), "{mode} l=15");
        assert_eq!(
            r15.surcharge_warning.as_deref(),
            Some(expected_warning),
            "{mode} l=15"
        );
    }

    parallel_srv.abort();
}
