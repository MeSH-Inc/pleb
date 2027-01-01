//! Wave 3 (`docs/89` Track 3) verification suite:
//! - Four multi-site docs-index producers: Sphinx (`searchindex.js`), MkDocs/Material
//!   (`search/search_index.json`), curated `/llms.txt`, and Rustdoc (`all.html`)
//! - CPU admission, JSON depth `<= 32`, `<= 16 MiB` / `<= 2 MiB` bounds, same-origin SSRF guards
//! - Parameterized `PageCache` (`docs-index-cache/` 24h TTL, hashed 1h 404/410 tombstones, `.gen` CAS,
//!   distinct storage footprint, `site-cache.json` untouched)
//! - End-to-end hermetic loopback flywheel: active `pleb map` + passive `pleb fetch` ->
//!   cached-only `pleb search --site` (`fuse_rrf` + short-circuit + `--no-site-index` + `no-store` custody)

mod common;

use common::TempStateDir;
use pleb::context::{clear_state_dir, RuntimeConfig, RuntimeContext};
use pleb::crawl::{map, MapOptions};
use pleb::docs_index::{
    check_json_depth, detect_html_docs_hints, parse_docs_index_admitted, query_docs_index_admitted,
    validate_same_origin_index_url, AnchorProvenance, DocsIndexError, DocsIndexFormat,
};
use pleb::fetch::{fetch_document, FetchOptions};
use pleb::http_evidence::HttpCacheEvidence;
use pleb::policy::page_cache::{
    clear_docs_index_cache, docs_index_cache_stats, evaluate_admission_expiry_with_profile,
    AcceptClass, PageCache, PageCacheKey, PageCacheLookup, PageCacheStoreInput,
    DOCS_INDEX_CACHE_PROFILE, PAGE_CACHE_PROFILE,
};
use pleb::policy::ContentOutcome;
use pleb::search::{
    parse_site_probe_target, search_with_endpoints, ProviderEndpoints, SearchOptions,
    SearchProvider,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

#[tokio::test]
async fn sphinx_mkdocs_llms_txt_and_rustdoc_parsers_rank_and_enforce_bounds() {
    // 1. Sphinx: exact symbol lookup, `-` sentinel -> `{objtype}-{fullname}`, alltitles, terms.
    let sphinx_root = Url::parse("https://docs.python.org/3/").unwrap();
    let sphinx_js = r#"Search.setIndex({
        "docnames": ["library/json", "using/cmdline"],
        "titles": ["json — JSON encoder and decoder", "Command line and environment"],
        "filenames": ["library/json.rst", "using/cmdline.rst"],
        "objtypes": {"0": "function", "1": "envvar"},
        "objects": {
            "json": {"dumps": [0, 0, 1, "", "dumps"]},
            "": {"PYTHONPATH": [1, 1, 1, "-", "PYTHONPATH"]}
        },
        "alltitles": {
            "Basic Usage": [[0, "basic-usage"]]
        },
        "titleterms": {"json": 0, "environment": [1]},
        "terms": {"serialize": [0]}
    });"#
        .as_bytes();
    let sphinx_idx = parse_docs_index_admitted(
        DocsIndexFormat::Sphinx,
        sphinx_root.clone(),
        sphinx_js.to_vec(),
    )
    .await
    .expect("valid Sphinx searchindex.js");

    let dumps_hits = query_docs_index_admitted(Arc::clone(&sphinx_idx), "json.dumps".into(), 5)
        .await
        .unwrap();
    assert!(!dumps_hits.is_empty());
    assert_eq!(
        dumps_hits[0].url,
        "https://docs.python.org/3/library/json.html#json.dumps"
    );
    assert!(dumps_hits[0].exact_symbol_match);
    assert_eq!(
        dumps_hits[0].anchor_provenance,
        Some(AnchorProvenance::Declared)
    );

    let env_hits = query_docs_index_admitted(Arc::clone(&sphinx_idx), "PYTHONPATH".into(), 5)
        .await
        .unwrap();
    assert_eq!(
        env_hits[0].url,
        "https://docs.python.org/3/using/cmdline.html#envvar-PYTHONPATH"
    );
    assert!(env_hits[0].exact_symbol_match);

    let heading_hits = query_docs_index_admitted(Arc::clone(&sphinx_idx), "basic usage".into(), 5)
        .await
        .unwrap();
    assert_eq!(
        heading_hits[0].url,
        "https://docs.python.org/3/library/json.html#basic-usage"
    );

    // Depth bound (> 32) rejected prior to serde_json parse.
    let deep_json = format!("Search.setIndex({}{})", "[".repeat(40), "]".repeat(40));
    assert!(!check_json_depth(deep_json.as_bytes(), 32));
    let depth_err =
        parse_docs_index_admitted(DocsIndexFormat::Sphinx, sphinx_root, deep_json.into_bytes())
            .await
            .unwrap_err();
    assert!(matches!(depth_err, DocsIndexError::DepthExceeded));

    // 2. MkDocs: section scoring, word-boundary excerpts, repeated-heading dedup.
    let mkdocs_root = Url::parse("https://docs.example.org/").unwrap();
    let mkdocs_json = br#"{
        "docs": [
            {"location": "config/", "title": "Config Guide", "text": "Configuration overview for lockfiles."},
            {"location": "config/#example", "title": "Example", "text": "This lockfile format configuration example shows deterministic pinning across workspaces."},
            {"location": "quickstart/", "title": "Quickstart", "text": "Getting started quickly."},
            {"location": "quickstart/#example", "title": "Example", "text": "Minimal quickstart hello world example."},
            {"location": "https://evil.example/steal", "title": "Off Origin", "text": "lockfile secret"}
        ]
    }"#;
    let mkdocs_idx =
        parse_docs_index_admitted(DocsIndexFormat::MkDocs, mkdocs_root, mkdocs_json.to_vec())
            .await
            .unwrap();
    let mk_hits = query_docs_index_admitted(mkdocs_idx, "lockfile".into(), 5)
        .await
        .unwrap();
    assert!(!mk_hits.is_empty());
    assert!(mk_hits.iter().all(|h| !h.url.contains("evil.example")));
    let ex_hit = mk_hits
        .iter()
        .find(|h| h.url == "https://docs.example.org/config/#example")
        .expect("config/#example should match lockfile");
    assert_eq!(ex_hit.title, "Example (Config Guide)");
    assert!(ex_hit.snippet.contains("lockfile format"));
    assert_eq!(ex_hit.anchor_provenance, Some(AnchorProvenance::Declared));

    // 3. llms.txt: curated headings + links, rejects HTML disguised as llms.txt, never exact_symbol_match.
    let llms_root = Url::parse("https://docs.example.org/").unwrap();
    let llms_bytes = b"# Example Docs\n\n## Storage\n- [Cache Layout](https://docs.example.org/storage/cache.md): Explains disk cache layout.\n- [Evil Link](https://attacker.example/bad.md): Off origin must be dropped.\n- [Meta Link](http://169.254.169.254/latest/meta-data): SSRF must be dropped.\n";
    let llms_idx = parse_docs_index_admitted(
        DocsIndexFormat::LlmsTxt,
        llms_root.clone(),
        llms_bytes.to_vec(),
    )
    .await
    .unwrap();
    let llms_hits = query_docs_index_admitted(llms_idx, "cache layout".into(), 5)
        .await
        .unwrap();
    assert_eq!(llms_hits.len(), 1);
    assert_eq!(
        llms_hits[0].url,
        "https://docs.example.org/storage/cache.md"
    );
    assert!(!llms_hits[0].exact_symbol_match);

    let html_disguised = b"<!DOCTYPE html><html><body>Not llms.txt</body></html>";
    assert!(parse_docs_index_admitted(
        DocsIndexFormat::LlmsTxt,
        llms_root,
        html_disguised.to_vec(),
    )
    .await
    .is_err());

    // 4. Rustdoc all.html: pure-HTML item inventory with exact item matching.
    let rustdoc_root = Url::parse("https://docs.rs/serde/1.0.219/serde/").unwrap();
    let all_html = br#"<!DOCTYPE html><html><body><main>
        <h3 id="traits">Traits</h3>
        <ul class="all-items">
            <li><a href="trait.Deserialize.html">Deserialize</a></li>
            <li><a href="de/trait.Visitor.html">de::Visitor</a></li>
            <li><a href="https://evil.example/trait.Fake.html">Fake</a></li>
        </ul>
        <h3 id="structs">Structs</h3>
        <ul class="all-items">
            <li><a href="struct.Serializer.html">Serializer</a></li>
        </ul>
    </main></body></html>"#;
    let rustdoc_idx =
        parse_docs_index_admitted(DocsIndexFormat::RustdocAll, rustdoc_root, all_html.to_vec())
            .await
            .unwrap();
    let rd_hits = query_docs_index_admitted(rustdoc_idx, "Deserialize".into(), 5)
        .await
        .unwrap();
    assert_eq!(rd_hits.len(), 1);
    assert_eq!(
        rd_hits[0].url,
        "https://docs.rs/serde/1.0.219/serde/trait.Deserialize.html"
    );
    assert!(rd_hits[0].exact_symbol_match);
}

#[test]
fn ssrf_guards_and_site_probe_target_reject_hostile_inputs() {
    let base = Url::parse("https://docs.example.org/guide/").unwrap();
    let hostile_html = r#"<html><head>
        <script src="http://169.254.169.254/latest/searchindex.js"></script>
        <script src="https://evil.example/search/main.js"></script>
        <script src="http://docs.example.org/searchindex.js"></script>
        <script src="../searchindex.js"></script>
    </head><body></body></html>"#;
    let hints = detect_html_docs_hints(&base, hostile_html);
    assert_eq!(hints.len(), 1);
    assert_eq!(
        hints[0].index_url.as_str(),
        "https://docs.example.org/searchindex.js"
    );

    assert!(validate_same_origin_index_url(&base, "http://169.254.169.254/x").is_none());
    assert!(validate_same_origin_index_url(&base, "javascript:alert(1)").is_none());
    assert!(
        validate_same_origin_index_url(&base, "https://user:pass@docs.example.org/x").is_none()
    );
    assert!(validate_same_origin_index_url(&base, "http://docs.example.org/downgrade").is_none());
    assert!(validate_same_origin_index_url(&base, "https://other.example.org/x").is_none());

    // SiteProbeTarget strict guards.
    let valid = parse_site_probe_target(
        "lockfile",
        &SearchOptions {
            site: Some("docs.python.org/3".into()),
            ..Default::default()
        },
        false,
    )
    .expect("valid public site target");
    assert_eq!(valid.host, "docs.python.org");
    assert_eq!(valid.path_prefix.as_deref(), Some("/3"));
    assert_eq!(valid.clean_query, "lockfile");

    // Inline `site:` is stripped cleanly from the scored query.
    let inline = parse_site_probe_target(
        "site:docs.rs/serde Deserialize",
        &SearchOptions::default(),
        false,
    )
    .expect("inline site target");
    assert_eq!(inline.host, "docs.rs");
    assert_eq!(inline.path_prefix.as_deref(), Some("/serde"));
    assert_eq!(inline.clean_query, "Deserialize");

    for (q, opts) in [
        (
            "lockfile",
            SearchOptions {
                site: Some("127.0.0.1:8080".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("169.254.169.254".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("localhost".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("user@docs.rs".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs:8443".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs?x=1".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("*.docs.rs".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs,rust-lang.org".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs".into()),
                provider: SearchProvider::Brave,
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs".into()),
                provider: SearchProvider::Federated,
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs".into()),
                no_site_index: true,
                ..Default::default()
            },
        ),
        (
            "lockfile",
            SearchOptions {
                site: Some("docs.rs".into()),
                exclude_site: Some("blog.docs.rs".into()),
                ..Default::default()
            },
        ),
        (
            "lockfile filetype:pdf",
            SearchOptions {
                site: Some("docs.rs".into()),
                ..Default::default()
            },
        ),
    ] {
        assert!(
            parse_site_probe_target(q, &opts, false).is_none(),
            "expected None for query={q:?} opts={opts:?}"
        );
    }
}

#[test]
fn docs_index_cache_profile_ttl_tombstones_generation_fencing_and_storage_footprint() {
    let state = TempStateDir::new();
    let now = 1_750_000_000u64;
    let ev = HttpCacheEvidence {
        cache_control: vec!["public, max-age=172800".into()],
        anonymous_cache_request: true,
        cache_evidence_complete: true,
        verified_public_egress: true,
        ..Default::default()
    };

    // page-cache caps at 3600s; docs-index-cache caps at 86400s (24h).
    let page_exp = evaluate_admission_expiry_with_profile(
        &PAGE_CACHE_PROFILE,
        &ev,
        200,
        ContentOutcome::Complete,
        1024,
        None,
        None,
        now,
    )
    .unwrap();
    let docs_exp = evaluate_admission_expiry_with_profile(
        &DOCS_INDEX_CACHE_PROFILE,
        &ev,
        200,
        ContentOutcome::Complete,
        1024,
        None,
        None,
        now,
    )
    .unwrap();
    assert_eq!(page_exp - now, 3_600);
    assert_eq!(docs_exp - now, 86_400);

    let cache = PageCache::for_docs_index(state.path().to_path_buf());
    let gen0 = cache.current_generation().unwrap();
    let idx_url = Url::parse("https://docs.example.org/search/search_index.json").unwrap();
    let key = PageCacheKey::build(&idx_url, AcceptClass::Raw).key_hex();
    let stored = cache
        .store(
            gen0,
            None,
            &key,
            &PageCacheStoreInput {
                request_url: idx_url.to_string(),
                final_url: idx_url.to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("application/json".into()),
                strategy: "docs_index_mkdocs".into(),
                content_outcome: ContentOutcome::Complete,
                body: b"{\"docs\":[]}",
            },
            &ev,
            now,
        )
        .unwrap();
    assert!(stored);

    // Negative tombstones: 404/410 accepted with hashed filename (zero plaintext paths); 429/500 refused.
    let secret_path = "https://docs.example.org/private-team-name/llms.txt";
    assert!(!cache
        .record_negative_tombstone(gen0, "direct", secret_path, 429, 3600, now)
        .unwrap());
    assert!(!cache
        .record_negative_tombstone(gen0, "direct", secret_path, 500, 3600, now)
        .unwrap());
    assert!(cache
        .record_negative_tombstone(gen0, "direct", secret_path, 404, 3600, now)
        .unwrap());
    assert!(cache.is_negative_tombstone_active("direct", secret_path, now + 10));
    assert!(!cache.is_negative_tombstone_active("direct", secret_path, now + 3601));
    for entry in std::fs::read_dir(state.path().join("docs-index-cache")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.contains("private-team-name"));
    }

    // Status stats and storage footprint classify `docs-index-cache/` distinctly.
    let stats = docs_index_cache_stats(state.path());
    assert_eq!(stats.entries, 1);
    assert!(stats.bytes > 0);
    assert!(!state.path().join("site-cache.json").exists());

    // `clear_docs_index_cache` bumps `.gen` so stale-generation writers cannot resurrect entries.
    clear_docs_index_cache(state.path()).unwrap();
    assert_eq!(docs_index_cache_stats(state.path()).entries, 0);
    assert!(!cache.is_negative_tombstone_active("direct", secret_path, now + 10));
    assert!(!cache
        .store(
            gen0,
            None,
            &key,
            &PageCacheStoreInput {
                request_url: idx_url.to_string(),
                final_url: idx_url.to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("application/json".into()),
                strategy: "docs_index_mkdocs".into(),
                content_outcome: ContentOutcome::Complete,
                body: b"{\"docs\":[]}",
            },
            &ev,
            now,
        )
        .unwrap());
    assert!(matches!(cache.lookup(&key, now), PageCacheLookup::Miss));
}

#[tokio::test]
async fn hermetic_loopback_flywheel_map_passive_fetch_search_rrf_and_no_store_custody() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let index_hits = Arc::new(AtomicUsize::new(0));
    let web_hits = Arc::new(AtomicUsize::new(0));
    let no_store_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let index_hits_srv = Arc::clone(&index_hits);
    let web_hits_srv = Arc::clone(&web_hits);
    let no_store_srv = Arc::clone(&no_store_mode);
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let index_hits = Arc::clone(&index_hits_srv);
            let web_hits = Arc::clone(&web_hits_srv);
            let no_store = Arc::clone(&no_store_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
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
                let resp = match path.split('?').next().unwrap_or(path) {
                    "/" => {
                        let body = r#"<!DOCTYPE html><html><head>
                            <title>Docs Home</title>
                            <meta name="generator" content="mkdocs-1.6.1">
                            <script src="search/main.js"></script>
                        </head><body><main><h1>Docs Home</h1><p>Welcome to the documentation.</p><a href="/guide/">Guide</a></main></body></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/guide/" => {
                        let body = r#"<!DOCTYPE html><html><head>
                            <title>Guide</title>
                            <meta name="generator" content="mkdocs-1.6.1">
                            <script src="../search/main.js"></script>
                        </head><body><main><h1>Guide</h1><p>Intro paragraph.</p><h2 id="lockfile-format">Lockfile Format</h2><p>The deterministic lockfile format stores SHA-256 hashes.</p></main></body></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/search/search_index.json" => {
                        index_hits.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"docs":[
                            {"location":"guide/","title":"Guide","text":"Overview of guides."},
                            {"location":"guide/#lockfile-format","title":"Lockfile Format","text":"The deterministic lockfile format stores SHA-256 hashes for reproducible builds."}
                        ]}"#;
                        let cc = if no_store.load(Ordering::SeqCst) {
                            "no-store"
                        } else {
                            "public, max-age=3600"
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: {cc}\r\nETag: \"mk-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/ddg" => {
                        web_hits.fetch_add(1, Ordering::SeqCst);
                        let body = format!(
                            r#"<html><body><div class="result"><a class="result__a" href="http://{addr}/guide/">Guide</a><a class="result__snippet">Guide snippet</a></div></body></html>"#
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let endpoints = ProviderEndpoints {
        ddg_url: format!("http://{addr}/ddg"),
        ..Default::default()
    };

    // A. Cold `--site` search MUST NOT probe `/search/search_index.json` speculatively!
    let cold_state = TempStateDir::new();
    let cold_cfg = RuntimeConfig {
        state_dir: cold_state.path().to_path_buf(),
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    };
    let cold_ctx = RuntimeContext::new(cold_cfg).unwrap();
    let cold_res = search_with_endpoints(
        &cold_ctx,
        "lockfile format",
        &SearchOptions {
            site: Some(addr.to_string()),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(
        index_hits.load(Ordering::SeqCst),
        0,
        "cold search must make 0 speculative index probes"
    );
    assert!(cold_res.site_source.is_none());
    assert_eq!(web_hits.load(Ordering::SeqCst), 1);

    // B. Active `pleb map` discovers MkDocs index, warms `docs-index-cache/`, then `search --site`
    // hits the cached index with 0 web calls and preserves `#lockfile-format` anchor!
    let map_res = map(
        &cold_ctx,
        &format!("http://{addr}/"),
        MapOptions {
            focus: Some("lockfile format".into()),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(map_res.docs_index_format.as_deref(), Some("mkdocs"));
    assert!(map_res.from_docs_index >= 1);
    assert!(map_res
        .urls
        .iter()
        .any(|u| u.ends_with("/guide/#lockfile-format")));
    assert_eq!(index_hits.load(Ordering::SeqCst), 1);

    let warm_res = search_with_endpoints(
        &cold_ctx,
        "lockfile format",
        &SearchOptions {
            site: Some(addr.to_string()),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(warm_res.provider, "docs_index");
    assert_eq!(warm_res.site_source.as_deref(), Some("mkdocs"));
    assert_eq!(warm_res.estimated_credits, Some(0));
    assert_eq!(
        warm_res.results[0].url,
        format!("http://{addr}/guide/#lockfile-format")
    );
    // Zero extra web search hits AND zero extra index HTTP fetches (served from docs-index-cache / LRU)!
    assert_eq!(web_hits.load(Ordering::SeqCst), 1);
    assert_eq!(index_hits.load(Ordering::SeqCst), 1);

    // `--no-site-index` bypasses the cached docs index and hits web search instead.
    let bypassed = search_with_endpoints(
        &cold_ctx,
        "lockfile format",
        &SearchOptions {
            site: Some(addr.to_string()),
            no_site_index: true,
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_ne!(bypassed.provider, "docs_index");
    assert!(bypassed.site_source.is_none());
    assert_eq!(web_hits.load(Ordering::SeqCst), 2);

    // `clear_state_dir` wipes `docs-index-cache/` cleanly.
    clear_state_dir(cold_state.path()).unwrap();
    assert_eq!(docs_index_cache_stats(cold_state.path()).entries, 0);

    // C. Passive `pleb fetch` flywheel: 0 extra index requests during fetch, then `search --site`
    // fetches the passively-declared index and honors `Cache-Control: no-store` derivative custody!
    let passive_state = TempStateDir::new();
    let passive_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: passive_state.path().to_path_buf(),
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();
    no_store_mode.store(true, Ordering::SeqCst);
    let before_fetch = index_hits.load(Ordering::SeqCst);
    let _ = fetch_document(
        &passive_ctx,
        &format!("http://{addr}/guide/"),
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        index_hits.load(Ordering::SeqCst),
        before_fetch,
        "passive fetch flywheel must issue 0 extra index requests"
    );

    let passive_search = search_with_endpoints(
        &passive_ctx,
        "lockfile format",
        &SearchOptions {
            site: Some(addr.to_string()),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(passive_search.provider, "docs_index");
    assert_eq!(passive_search.site_source.as_deref(), Some("mkdocs"));
    assert_eq!(index_hits.load(Ordering::SeqCst), before_fetch + 1);
    // Because `/search/search_index.json` returned `Cache-Control: no-store`:
    // 1) Zero `.plebcache` entry stored in `docs-index-cache/`.
    // 2) Zero derivative stored in `search-cache/`.
    assert_eq!(docs_index_cache_stats(passive_state.path()).entries, 0);
    assert!(
        !passive_state.path().join("search-cache").exists(),
        "no-store docs index derivatives must never persist in search-cache"
    );

    server.abort();
}

#[tokio::test]
async fn rrf_fusion_exact_symbol_short_circuit_public_only_gate_and_authenticated_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let brave_hits = Arc::new(AtomicUsize::new(0));
    let brave_hits_srv = Arc::clone(&brave_hits);

    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let brave_hits = Arc::clone(&brave_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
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
                let resp = match path.split('?').next().unwrap_or(path) {
                    "/" => {
                        let body = r#"<!DOCTYPE html><html><head>
                            <meta name="generator" content="Sphinx 7.4.7">
                            <script src="searchindex.js"></script>
                        </head><body><main><h1>PyDocs</h1></main></body></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/searchindex.js" => {
                        let body = r#"Search.setIndex({
                            "docnames": ["library/json", "howto/sockets"],
                            "titles": ["json", "Socket Programming HOWTO"],
                            "filenames": ["library/json.rst", "howto/sockets.rst"],
                            "objtypes": {"0": "function"},
                            "objects": {"json": {"dumps": [0, 0, 1, "", "dumps"]}},
                            "titleterms": {"socket": [1]},
                            "terms": {"streaming": [1]}
                        });"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/brave" => {
                        brave_hits.fetch_add(1, Ordering::SeqCst);
                        let body = format!(
                            r#"{{"web":{{"results":[{{"title":"Web Only Socket Page","url":"http://{addr}/web-extra.html","description":"Extra web result from Brave"}}]}}}}"#
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    // Seed a local Brave API key strictly inside this isolated state dir (no process env mutation).
    std::fs::write(
        state.path().join("credentials.json"),
        r#"{"brave":"test-brave-key-wave3"}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            state.path().join("credentials.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();

    // Warm Sphinx index via `pleb map`.
    let mapped = map(
        &ctx,
        &format!("http://{addr}/"),
        MapOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(mapped.docs_index_format.as_deref(), Some("sphinx"));

    let endpoints = ProviderEndpoints {
        brave_url: format!("http://{addr}/brave"),
        ..Default::default()
    };

    // 1. Exact Sphinx symbol (`json.dumps`) short-circuits Brave even though Brave is configured!
    let sym_res = search_with_endpoints(
        &ctx,
        "json.dumps",
        &SearchOptions {
            site: Some(addr.to_string()),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(sym_res.provider, "docs_index");
    assert_eq!(sym_res.site_source.as_deref(), Some("sphinx"));
    assert_eq!(sym_res.estimated_credits, Some(0));
    assert_eq!(brave_hits.load(Ordering::SeqCst), 0);
    assert_eq!(
        sym_res.results[0].url,
        format!("http://{addr}/library/json.html#json.dumps")
    );

    // Repeat exact-symbol search hits `search-cache` v6 cleanly!
    let cached_sym = search_with_endpoints(
        &ctx,
        "json.dumps",
        &SearchOptions {
            site: Some(addr.to_string()),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert!(cached_sym.cached);
    assert_eq!(cached_sym.provider, "docs_index");
    assert_eq!(cached_sym.site_source.as_deref(), Some("sphinx"));

    // 2. Non-exact full-text query (`streaming`) fuses Brave + Sphinx via `fuse_rrf`!
    let fused = search_with_endpoints(
        &ctx,
        "streaming",
        &SearchOptions {
            site: Some(addr.to_string()),
            ..Default::default()
        },
        &endpoints,
    )
    .await
    .unwrap();
    assert_eq!(brave_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fused.site_source.as_deref(), Some("sphinx"));
    assert!(fused.providers_used.contains(&"brave"));
    assert!(fused.providers_used.contains(&"docs_index"));
    assert!(fused
        .results
        .iter()
        .any(|r| r.url.ends_with("/web-extra.html")));
    assert!(fused
        .results
        .iter()
        .any(|r| r.url.ends_with("/howto/sockets.html")));

    // 3. `mcp_public_only` refuses unverified (`verified_public_egress: false`) docs-index hints!
    let pub_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        mcp_public_only: true,
        allow_local_page_cache_for_tests: false,
        ..Default::default()
    })
    .unwrap();
    assert!(
        pleb::docs_index::inspect_search_site_index_fingerprint(&pub_ctx, "127.0.0.1", None, true,)
            .is_none(),
        "unverified local hints must be invisible when require_verified_public=true"
    );

    // 4. `AuthenticatedContext` writes ZERO disk cache under `docs-index-cache/`.
    let auth_state = TempStateDir::new();
    let pin = pleb::auth::storage_state::CookieDomainPin::parse("localhost").unwrap();
    let jar = pleb::auth::storage_state::PinnedCookieJar::from_cookie_header_reader(
        b"session=abc".as_slice(),
        pin,
    )
    .unwrap();
    let auth_ctx = pleb::context::AuthenticatedContext::new(
        RuntimeConfig {
            state_dir: auth_state.path().to_path_buf(),
            ..Default::default()
        },
        jar,
        None,
    );
    let _ = map(
        &auth_ctx,
        &format!("http://localhost:{}/", addr.port()),
        MapOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        !auth_state.path().join("docs-index-cache").exists(),
        "AuthenticatedContext must never create docs-index-cache"
    );

    server.abort();
}

#[tokio::test]
async fn map_focus_sparse_llms_txt_hub_does_not_crowd_out_exact_sitemap_hits() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host_port = format!("127.0.0.1:{}", addr.port());
    let sitemap_body = format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
            "  <url><loc>http://{hp}/workers/platform/limits/</loc></url>\n",
            "  <url><loc>http://{hp}/workers/platform/pricing/</loc></url>\n",
            "  <url><loc>http://{hp}/changelog/2026/</loc></url>\n",
            "</urlset>\n",
        ),
        hp = host_port
    );
    let llms_body = format!(
        concat!(
            "# Developer Platform\n",
            "## Developer Platform\n",
            "- [Workers](http://{hp}/workers/llms.txt): Developer platform serverless runtime\n",
            "- [Workers AI](http://{hp}/workers-ai/llms.txt): Developer platform inference\n",
            "- [Containers](http://{hp}/containers/llms.txt): Developer platform containers\n",
            "- [Artifacts](http://{hp}/artifacts/llms.txt): Developer platform storage\n",
            "- [Durable Objects](http://{hp}/durable-objects/llms.txt): Developer platform state\n",
            "- [Direct Auth Guide](http://{hp}/docs/direct-auth): Configure OAuth tokens and scopes\n",
        ),
        hp = host_port
    );
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sm = sitemap_body.clone();
            let lm = llms_body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                    "/" => (
                        "200 OK",
                        "text/html",
                        b"<html><head><title>Portal</title></head><body><h1>Docs Portal</h1></body></html>".to_vec(),
                    ),
                    "/llms.txt" => ("200 OK", "text/plain; charset=utf-8", lm.into_bytes()),
                    "/sitemap.xml" => ("200 OK", "application/xml", sm.into_bytes()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();
    let base = format!("http://{host_port}/");

    // 1. Regression test: sparse `/llms.txt` product hub must NOT crowd out exact 3-term sitemap hit.
    let res = map(
        &ctx,
        &base,
        MapOptions {
            limit: 3,
            focus: Some("workers platform limits".to_string()),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(res.docs_index_format.as_deref(), Some("llms_txt"));
    assert!(
        res.urls
            .first()
            .is_some_and(|u| u.ends_with("/workers/platform/limits/")),
        "expected exact 3-term sitemap match first, got {:?}",
        res.urls
    );

    // 2. Inverse test: a non-hub `/llms.txt` doc page whose title + author description matches
    // multiple focus terms still ranks first ahead of weak sitemap entries.
    let inv = map(
        &ctx,
        &base,
        MapOptions {
            limit: 3,
            focus: Some("oauth tokens scopes".to_string()),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        inv.urls
            .first()
            .is_some_and(|u| u.ends_with("/docs/direct-auth")),
        "expected matching curated llms.txt doc page first, got {:?}",
        inv.urls
    );

    server.abort();
}

#[tokio::test]
async fn no_cache_navigation_keeps_redirected_hints_without_passive_writes() {
    use common::{MockHttpResponse, MockHttpServer};
    use pleb::fetch::fetch_document_with_links;
    use pleb::policy::SourceMode;

    let server = MockHttpServer::spawn(|req| match req.route() {
        "/start" => MockHttpResponse::redirect("302 Found", "/manual/"),
        "/manual/" => MockHttpResponse::html(r#"<!doctype html>
            <meta name="generator" content="MkDocs"><script src="search/main.js"></script>
            <main><h1>Switches</h1><p>Inspect the coil rating before testing a winding.</p>
            <a href="guide/">Relay guide</a></main>"#),
        "/manual/search/search_index.json" => MockHttpResponse::ok("application/json",
            r#"{"docs":[{"location":"guide/#rating","title":"Coil rating","text":"Check the relay coil rating."}]}"#),
        _ => MockHttpResponse::not_found(),
    }).await;
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        allow_local_page_cache_for_tests: true,
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();
    let url = server.url("/start");
    let options = FetchOptions {
        no_cache: true,
        respect_robots: false,
        source: SourceMode::Literal,
        ..Default::default()
    };
    let ordinary = fetch_document(&ctx, &url, &options).await.unwrap();
    assert_eq!(ordinary.content_outcome, ContentOutcome::Complete);
    assert_eq!(server.hit_count(), 2);
    for links in [false, true] {
        server.reset_recorded();
        let result = fetch_document_with_links(&ctx, &url, &options, links)
            .await
            .unwrap();
        assert_eq!(result.output.content, ordinary.content);
        assert_eq!(result.docs_index_hints.len(), 1);
        assert_eq!(
            result.docs_index_hints[0].index_url.as_str(),
            server.url("/manual/search/search_index.json")
        );
        assert_eq!(
            result.discovered_links_with_titles.len(),
            usize::from(links)
        );
        if links {
            assert_eq!(
                result.discovered_links_with_titles[0].0.as_str(),
                server.url("/manual/guide/")
            );
        }
        assert_eq!(server.hits_for("/start"), 1);
        assert_eq!(server.hits_for("/manual/"), 1);
        assert_eq!(server.hit_count(), 2);
    }
    let hints = || {
        ctx.docs_index_cache
            .lookup_host_hints("direct", "127.0.0.1", 0)
    };
    assert!(hints().is_empty());
    server.reset_recorded();
    let result = map(
        &ctx,
        &server.url("/manual/"),
        MapOptions {
            focus: Some("coil rating".into()),
            no_cache: true,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.docs_index_format.as_deref(), Some("mkdocs"));
    assert!(result
        .urls
        .iter()
        .any(|s| s.ends_with("/manual/guide/#rating")));
    // Map also discovers sitemaps and traverses the linked guide. No path
    // should be requested twice or retried through an alternate source.
    let mut paths: Vec<_> = server.recorded().into_iter().map(|r| r.path).collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            "/manual/",
            "/manual/guide/",
            "/manual/search/search_index.json",
            "/manual/sitemap.xml",
            "/robots.txt",
            "/sitemap.xml",
        ]
    );
    assert!(hints().is_empty());
    assert!(docs_index_cache_stats(state.path()).is_empty());

    // The same page may record its hints when caching is enabled.
    server.reset_recorded();
    let result = fetch_document_with_links(
        &ctx,
        &url,
        &FetchOptions {
            no_cache: false,
            ..options
        },
        true,
    )
    .await
    .unwrap();
    assert_eq!(result.docs_index_hints.len(), 1);
    assert_eq!(hints().len(), 1);
    assert_eq!(server.hit_count(), 2);
}
