use crate::common::{
    build_minimal_text_pdf, mcp_tool_call, page_meta, page_text, page_texts, test_runtime_config,
    McpTestClient, MockHttpResponse, MockHttpServer, PlebCmd, TempStateDir,
};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;

use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::{clear_state_dir, RuntimeContext};
use pleb::crawl::{crawl, map, CrawlOptions, DocumentLeafKind, MapOptions};
use pleb::extract::ExtractOptions;
use pleb::fetch::{fetch_document, ContentOutcome, FetchError, FetchOptions};
use pleb::policy::page_cache::{page_cache_stats, AcceptClass};
use pleb::policy::{PageCacheStoreInput, RenderMode};
use pleb::transport::HttpCacheEvidence;

fn cache_ctx(dir: &TempStateDir) -> RuntimeContext {
    let mut cfg = test_runtime_config(dir.path());
    cfg.allow_local_page_cache_for_tests = true;
    RuntimeContext::new(cfg).unwrap()
}

fn cache_input<'a>(
    url: &str,
    content_type: &str,
    strategy: &str,
    body: &'a [u8],
) -> PageCacheStoreInput<'a> {
    PageCacheStoreInput {
        request_url: url.into(),
        final_url: url.into(),
        extract_base_url: None,
        navigational_links: None,
        status_code: 200,
        content_type: Some(content_type.into()),
        strategy: strategy.into(),
        content_outcome: ContentOutcome::Complete,
        body,
    }
}

fn html_input<'a>(url: &str, body: &'a [u8]) -> PageCacheStoreInput<'a> {
    cache_input(url, "text/html", "http1", body)
}

fn cache_ev(etag: Option<&str>, cc: &[&str]) -> HttpCacheEvidence {
    HttpCacheEvidence {
        etag: etag.map(str::to_string),
        cache_control: cc.iter().map(|s| (*s).to_string()).collect(),
        cache_evidence_complete: true,
        ..Default::default()
    }
}

fn html_cc(cc: &str, body: impl AsRef<[u8]>) -> MockHttpResponse {
    MockHttpResponse::build(
        "200 OK",
        "text/html",
        &[("Cache-Control", cc)],
        body.as_ref(),
    )
}

fn html_utf8_cc(cc: &str, extra: &[(&str, &str)], body: impl AsRef<[u8]>) -> MockHttpResponse {
    let mut headers = vec![("Cache-Control", cc)];
    headers.extend_from_slice(extra);
    MockHttpResponse::build(
        "200 OK",
        "text/html; charset=utf-8",
        &headers,
        body.as_ref(),
    )
}

fn cronet_opts() -> FetchOptions {
    FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    }
}

fn crawl_opts(max_depth: u32, max_pages: u32, respect_robots: bool) -> CrawlOptions {
    CrawlOptions {
        max_depth,
        max_pages,
        respect_robots,
        ..Default::default()
    }
}

#[tokio::test]
async fn fresh_hit_serves_section_offset_focus_no_cache_bypasses_and_status_reports_stats() {
    let html = concat!(
        "<!doctype html><html><head><title>System Guide</title></head><body><main>",
        "<h1>System Guide</h1>",
        "<h2>Overview</h2><p>High-level system overview text for testing pagination cache hits.</p>",
        "<h2>Architecture</h2><p>Latency budget targets sub-50ms p99 across storage shards.</p>",
        "<h2>Operations</h2><p>Runbooks for graceful restarts and zero-downtime rollouts.</p>",
        "</main></body></html>"
    );
    let server =
        MockHttpServer::spawn(move |_| html_utf8_cc("public, max-age=120", &[], html)).await;
    let url = server.url("/guide");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);

    let first = fetch_document(&ctx, &url, &cronet_opts()).await.unwrap();
    assert!(!first.cached);
    assert_eq!(first.content_outcome, ContentOutcome::Complete);
    assert_eq!(server.hit_count(), 1);

    // Follow-up --section, --focus, and --offset reads hit cache with ZERO network requests.
    let sec = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            extract: ExtractOptions {
                sections: vec!["Architecture".to_string()],
                ..Default::default()
            },
            ..cronet_opts()
        },
    )
    .await
    .unwrap();
    assert!(sec.cached);
    assert_eq!(sec.acquired_sha256, first.acquired_sha256);
    assert!(sec.content.contains("Latency budget targets"));
    assert!(!sec.content.contains("Runbooks for graceful"));
    assert_eq!(server.hit_count(), 1);

    let focused = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            extract: ExtractOptions {
                focus: Some("latency".to_string()),
                ..Default::default()
            },
            ..cronet_opts()
        },
    )
    .await
    .unwrap();
    assert!(focused.cached);
    assert!(focused.content.contains("Latency budget"));
    assert_eq!(server.hit_count(), 1);

    let sliced = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            extract: ExtractOptions {
                offset: 20,
                max_bytes: Some(120),
                ..Default::default()
            },
            ..cronet_opts()
        },
    )
    .await
    .unwrap();
    assert!(sliced.cached);
    assert_eq!(server.hit_count(), 1);

    // --no-cache bypasses local cache and hits origin.
    let bypassed = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            no_cache: true,
            ..cronet_opts()
        },
    )
    .await
    .unwrap();
    assert!(!bypassed.cached);
    assert_eq!(server.hit_count(), 2);

    // `pleb status --json` reports page_cache { entries, bytes }.
    let status_out = PlebCmd::new(dir.path())
        .with_state_dir_flag()
        .args(["--json", "status"])
        .output();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["page_cache"]["entries"], 1);
    assert!(status_json["page_cache"]["bytes"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn outline_and_section_share_a_cached_markdown_response() {
    let body = "Guide\n=====\n\nSetup\n-----\n\nInstall the client.\n\n## Usage\n\nRun the client.";
    let server = MockHttpServer::spawn(move |_| {
        MockHttpResponse::build(
            "200 OK",
            "text/markdown",
            &[("Cache-Control", "public, max-age=120")],
            body.as_bytes(),
        )
    })
    .await;
    let url = server.url("/guide.md");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let options = FetchOptions {
        extract: ExtractOptions {
            outline: true,
            ..Default::default()
        },
        ..cronet_opts()
    };
    let outline = fetch_document(&ctx, &url, &options).await.unwrap();
    assert!(!outline.cached);
    assert!(outline.content.contains("- ## Setup ("));
    assert_eq!(server.hit_count(), 1);

    let section = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            extract: ExtractOptions {
                sections: vec!["Setup".into()],
                ..Default::default()
            },
            ..options
        },
    )
    .await
    .unwrap();
    assert!(section.cached);
    assert_eq!(section.acquired_sha256, outline.acquired_sha256);
    assert_eq!(section.content, "## Setup\n\nInstall the client.");
    assert_eq!(server.hit_count(), 1);
}

#[tokio::test]
async fn stale_entry_revalidates_304_and_evicts_when_304_declares_no_store() {
    let revoke_hits = Arc::new(AtomicUsize::new(0));
    let revoke_c = Arc::clone(&revoke_hits);
    let server = MockHttpServer::spawn(move |req| {
        let has_v1 = req
            .header("if-none-match")
            .is_some_and(|v| v.contains("\"v1\""));
        match req.path.as_str() {
            "/reval" if has_v1 => MockHttpResponse::build(
                "304 Not Modified",
                "",
                &[("ETag", "\"v1\""), ("Cache-Control", "public, max-age=120")],
                b"",
            ),
            "/reval" => MockHttpResponse::build(
                "200 OK",
                "text/html",
                &[("Cache-Control", "no-cache"), ("ETag", "\"v1\"")],
                b"<html><body><main><h1>Revalidated Page</h1><p>Stable body content.</p></main></body></html>",
            ),
            "/revoke" => {
                let count = revoke_c.fetch_add(1, Ordering::SeqCst) + 1;
                if has_v1 && count == 2 {
                    MockHttpResponse::build(
                        "304 Not Modified",
                        "",
                        &[("Cache-Control", "no-store")],
                        b"",
                    )
                } else if count == 1 {
                    MockHttpResponse::build(
                        "200 OK",
                        "text/html",
                        &[("Cache-Control", "no-cache"), ("ETag", "\"v1\"")],
                        b"<html><body><main><h1>Initial Revokable</h1><p>Old version.</p></main></body></html>",
                    )
                } else {
                    html_cc(
                        "no-store",
                        "<html><body><main><h1>Fresh Replacement</h1><p>Updated uncacheable content.</p></main></body></html>",
                    )
                }
            }
            _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
        }
    })
    .await;

    let base = server.base_url();
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = cronet_opts();

    // 1. First fetch stores `no-cache` + ETag at expires_at = now.
    let r1 = fetch_document(&ctx, &format!("{base}/reval"), &opts)
        .await
        .unwrap();
    assert!(!r1.cached);
    assert!(r1.content.contains("Stable body content"));
    assert_eq!(server.hits_for("/reval"), 1);

    // 2. Second fetch sends If-None-Match -> 304 refreshes TTL -> cached = true.
    let r2 = fetch_document(&ctx, &format!("{base}/reval"), &opts)
        .await
        .unwrap();
    assert!(r2.cached);
    assert!(r2.content.contains("Stable body content"));
    assert_eq!(server.hits_for("/reval"), 2);

    // 3. Third fetch is now fresh (max-age=120 from 304) -> zero origin request!
    let r3 = fetch_document(&ctx, &format!("{base}/reval"), &opts)
        .await
        .unwrap();
    assert!(r3.cached);
    assert_eq!(server.hits_for("/reval"), 2);

    // 4. `/revoke`: first fetch stores; second receives 304 with Cache-Control: no-store,
    // evicts cached entry, and retries unconditionally to get fresh replacement.
    let v1 = fetch_document(&ctx, &format!("{base}/revoke"), &opts)
        .await
        .unwrap();
    assert!(!v1.cached);
    assert!(v1.content.contains("Old version"));

    let v2 = fetch_document(&ctx, &format!("{base}/revoke"), &opts)
        .await
        .unwrap();
    assert!(!v2.cached);
    assert!(v2.content.contains("Updated uncacheable content"));
    assert_eq!(revoke_hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn non_cacheable_policies_and_redirect_set_cookie_are_never_cached() {
    let body =
        "<html><body><main><h1>Policy Page</h1><p>Substantive body text.</p></main></body></html>";
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/redir-signed" => MockHttpResponse::redirect("302 Found", "/via?token=secret"),
        "/via?token=secret" => MockHttpResponse::redirect("302 Found", "/clean-target"),
        "/signed-mirror" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[(
                "Link",
                "</clean.md?sig=x&se=y>; rel=\"alternate\"; type=\"text/markdown\"",
            )],
            body.as_bytes(),
        ),
        "/redir-cookie" => MockHttpResponse::build(
            "302 Found",
            "",
            &[
                ("Location", "/clean-target"),
                ("Set-Cookie", "sid=abc; Path=/"),
            ],
            b"",
        ),
        "/clean-target" | "/clean-target?api_key=x" => html_cc("public, max-age=300", body),
        "/no-store" => html_cc("no-store", body),
        "/private" => html_cc("private, max-age=300", body),
        "/vary-cookie" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[("Vary", "Cookie"), ("Cache-Control", "max-age=300")],
            body.as_bytes(),
        ),
        "/vary-star" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[("Vary", "*"), ("Cache-Control", "max-age=300")],
            body.as_bytes(),
        ),
        "/cookie-html" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[
                ("Set-Cookie", "sid=abc"),
                (
                    "Link",
                    "</clean.md>; rel=\"alternate\"; type=\"text/markdown\"",
                ),
            ],
            body.as_bytes(),
        ),
        "/clean.md" | "/clean.md?sig=x&se=y" => {
            assert!(req.header("cookie").is_none());
            MockHttpResponse::build(
                "200 OK",
                "text/markdown",
                &[("Cache-Control", "max-age=300")],
                b"# Public mirror\n\nIndependent of the cookie-setting HTML page.",
            )
        }
        "/vary-auth" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[
                ("Vary", "Authorization, Accept-Encoding"),
                ("Cache-Control", "max-age=300"),
            ],
            body.as_bytes(),
        ),
        "/vary-accept" if req.accepts("text/markdown") => MockHttpResponse::build(
            "200 OK",
            "text/markdown",
            &[("Vary", "accept"), ("Cache-Control", "public, max-age=300")],
            b"# Negotiated variant",
        ),
        "/vary-accept" => MockHttpResponse::build(
            "200 OK",
            "text/html",
            &[
                ("Vary", "Accept, Accept-Encoding"),
                ("Cache-Control", "max-age=300"),
            ],
            body.as_bytes(),
        ),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
    })
    .await;

    let base = server.base_url();
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = cronet_opts();

    for uncacheable in [
        "/redir-cookie",
        "/redir-signed",
        "/clean-target?api_key=x",
        "/signed-mirror",
        "/no-store",
        "/private",
        "/vary-cookie",
        "/vary-star",
    ] {
        let a = fetch_document(&ctx, &format!("{base}{uncacheable}"), &opts)
            .await
            .unwrap();
        let b = fetch_document(&ctx, &format!("{base}{uncacheable}"), &opts)
            .await
            .unwrap();
        assert!(!a.cached, "{uncacheable} first fetch must not be cached");
        assert!(
            !b.cached,
            "{uncacheable} second fetch must NOT hit cache (forbidden policy)"
        );
    }

    for path in ["vary-accept", "vary-auth"] {
        // Vary: Accept, Accept-Encoding IS cacheable.
        let v1 = fetch_document(&ctx, &format!("{base}/{path}"), &opts)
            .await
            .unwrap();
        assert!(!v1.cached);
        let hits_before = server.hit_count();
        let v2 = fetch_document(&ctx, &format!("{base}/{path}"), &opts)
            .await
            .unwrap();
        assert!(v2.cached);
        assert_eq!(server.hit_count(), hits_before);
    }
    let negotiated = FetchOptions {
        source: pleb::policy::SourceMode::Negotiate,
        ..opts.clone()
    };
    let url = format!("{base}/vary-accept");
    let site = pleb::policy::SiteCache::key(&url::Url::parse(&url).unwrap());
    ctx.site_cache.record(&site, "cdp");
    let browser = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let browser_addr = browser.local_addr().unwrap();
    let mut browser_cfg = test_runtime_config(dir.path());
    browser_cfg.allow_local_page_cache_for_tests = true;
    browser_cfg.cdp_url = Some(format!("ws://{browser_addr}/devtools/browser/unexpected"));
    let browser_ctx = RuntimeContext::new(browser_cfg).unwrap();
    assert_eq!(browser_ctx.site_cache.get(&site).unwrap().strategy, "cdp");
    let before = server.hit_count();
    // Fail on the first connection, even if CDP could fall back to the cache.
    let auto = FetchOptions::default();
    let replay = tokio::select! {
        biased;
        _ = browser.accept() => panic!("fresh cache hit contacted the learned browser"),
        result = fetch_document(&browser_ctx, &url, &auto) => result.unwrap(),
    };
    assert!(replay.cached && replay.content.contains("Policy Page"));
    assert_eq!(server.hit_count(), before);
    for (options, cached, expected) in [
        (&negotiated, false, "Negotiated variant"),
        (&negotiated, true, "Negotiated variant"),
        (&opts, true, "Policy Page"),
    ] {
        let page = fetch_document(&ctx, &url, options).await.unwrap();
        assert_eq!(page.cached, cached);
        assert!(page.content.contains(expected), "{}", page.content);
    }
    let key = pleb::policy::page_cache::PageCacheKey::build(
        &url::Url::parse(&format!("{base}/vary-auth")).unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    assert!(
        matches!(ctx.page_cache.lookup(&key, pleb::policy::page_cache::now_unix_secs()), pleb::policy::PageCacheLookup::Fresh(entry) if !entry.verified_public_egress)
    );
    let strict = pleb::transport::RequestHeaderOptions {
        require_public_capture_headers: true,
        stateless_anonymous: true,
        ..Default::default()
    };
    let err = ctx
        .client()
        .unwrap()
        .get_ephemeral_hop(
            &format!("{base}/vary-auth"),
            Duration::from_secs(5),
            4096,
            &strict,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        pleb::transport::transport_error_kind(&err),
        Some(pleb::transport::TransportErrorKind::PublicCaptureDisallowed)
    );

    let cookie_url = format!("{base}/cookie-html");
    let md_url = format!("{base}/clean.md");
    let first = fetch_document(&ctx, &cookie_url, &opts).await.unwrap();
    assert_eq!(first.strategy, "markdown_mirror");
    assert!(!first.cached);
    let after = server.hit_count();
    let direct = fetch_document(
        &ctx,
        &md_url,
        &FetchOptions {
            source: pleb::policy::SourceMode::Negotiate,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(direct.cached);
    assert_eq!(server.hit_count(), after);
    let follow = fetch_document(&ctx, &cookie_url, &opts).await.unwrap();
    assert!(follow.cached);
    assert_eq!(follow.strategy, "markdown_mirror");
    assert_eq!(
        server.hit_count(),
        after + 1,
        "HTML must refetch, mirror must not"
    );
}

#[tokio::test]
async fn robots_recheck_blocks_cached_hit_corrupt_entry_recovers_and_auth_bypasses_cache() {
    let disallow_robots = Arc::new(AtomicBool::new(false));
    let disallow_c = Arc::clone(&disallow_robots);
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok(
            "text/plain",
            if disallow_c.load(Ordering::SeqCst) {
                "User-agent: *\nDisallow: /gated\n"
            } else {
                "User-agent: *\nAllow: /\n"
            },
        ),
        "/gated" => html_cc(
            "public, max-age=300",
            "<html><body><main><h1>Gated Doc</h1><p>Cached body text.</p></main></body></html>",
        ),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
    })
    .await;

    let url = server.url("/gated");
    let dir = TempStateDir::new();
    let ctx1 = cache_ctx(&dir);
    let robots_opts = FetchOptions {
        respect_robots: true,
        ..cronet_opts()
    };

    // 1. Initial fetch allowed by robots.txt -> caches entry.
    let ok = fetch_document(&ctx1, &url, &robots_opts).await.unwrap();
    assert!(!ok.cached);
    assert_eq!(server.hits_for("/gated"), 1);

    // 2. Flip robots.txt to Disallow -> fresh context with same state_dir MUST reject cached hit!
    drop(ctx1);
    disallow_robots.store(true, Ordering::SeqCst);
    let ctx2 = cache_ctx(&dir);
    let blocked = fetch_document(&ctx2, &url, &robots_opts)
        .await
        .expect_err("robots.txt disallow must block cached entry");
    assert!(matches!(blocked, FetchError::RobotsDisallowed { .. }));

    // 3. Authenticated RuntimeContext pointing at same state_dir MUST bypass existing cache!
    let pin = CookieDomainPin::parse("localhost").unwrap();
    let jar = PinnedCookieJar::from_json_bytes(br#"{"cookies":[]}"#, pin).unwrap();
    let mut auth_cfg = test_runtime_config(dir.path());
    auth_cfg.allow_local_page_cache_for_tests = true;
    let auth_ctx = RuntimeContext::new_authenticated(auth_cfg, jar, None).unwrap();
    let auth_res = fetch_document(
        &auth_ctx,
        &format!("http://localhost:{}/gated", server.port()),
        &cronet_opts(),
    )
    .await
    .unwrap();
    assert!(!auth_res.cached);
    assert_eq!(server.hits_for("/gated"), 2);

    // 4. Corrupt the `.plebcache` file on disk -> unauthenticated fetch detects checksum mismatch and refetches.
    let entry_file = std::fs::read_dir(dir.join("page-cache"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("plebcache"))
        .expect("cached entry file should exist");
    let mut bytes = std::fs::read(&entry_file).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    std::fs::write(&entry_file, &bytes).unwrap();

    let recovered = fetch_document(
        &ctx2,
        &url,
        &FetchOptions {
            respect_robots: false,
            ..cronet_opts()
        },
    )
    .await
    .unwrap();
    assert!(!recovered.cached);
    assert_eq!(server.hits_for("/gated"), 3);

    // 5. `clear_state_dir` wipes page-cache cleanly and resets stats to zero.
    assert_eq!(page_cache_stats(dir.path()).entries, 1);
    clear_state_dir(dir.path()).unwrap();
    assert_eq!(page_cache_stats(dir.path()).entries, 0);
    assert_eq!(page_cache_stats(dir.path()).bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardening_cache_304_no_cache_preservation_revision_cas_and_hop_privacy() {
    let no_cache_hits = Arc::new(AtomicUsize::new(0));
    let nc_c = Arc::clone(&no_cache_hits);
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/must-revalidate" => {
            let hit = nc_c.fetch_add(1, Ordering::SeqCst) + 1;
            if hit >= 2 && req.header("if-none-match") == Some("\"etag-nc\"") {
                // 304 deliberately omits Cache-Control: stored `no-cache` MUST remain active!
                MockHttpResponse::build("304 Not Modified", "", &[("ETag", "\"etag-nc\"")], b"")
            } else {
                MockHttpResponse::build(
                    "200 OK",
                    "text/html",
                    &[("Cache-Control", "no-cache"), ("ETag", "\"etag-nc\"")],
                    b"<html><body><main><h1>NC</h1><p>Always revalidate content.</p></main></body></html>",
                )
            }
        }
        "/private-redirect" => MockHttpResponse::build(
            "302 Found",
            "",
            &[("Cache-Control", "private"), ("Location", "/clean-final")],
            b"",
        ),
        "/clean-final" => html_cc(
            "public, max-age=600",
            "<html><body><main><h1>Final</h1><p>Clean final after private redirect.</p></main></body></html>",
        ),
        "/conflicting-max-age" => html_cc(
            "max-age=60, max-age=300",
            "<html><body><main><h1>Conflict</h1><p>Conflicting max-age.</p></main></body></html>",
        ),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
    })
    .await;

    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = cronet_opts();

    // 1. 200 with Cache-Control: no-cache + ETag -> 2nd read sends 304 (omitting CC) -> 3rd read MUST STILL hit origin!
    let nc_url = server.url("/must-revalidate");
    let r1 = fetch_document(&ctx, &nc_url, &opts).await.unwrap();
    assert!(!r1.cached);
    assert_eq!(no_cache_hits.load(Ordering::SeqCst), 1);

    let r2 = fetch_document(&ctx, &nc_url, &opts).await.unwrap();
    assert!(r2.cached);
    assert_eq!(no_cache_hits.load(Ordering::SeqCst), 2);

    let r3 = fetch_document(&ctx, &nc_url, &opts).await.unwrap();
    assert!(r3.cached);
    assert_eq!(
        no_cache_hits.load(Ordering::SeqCst),
        3,
        "3rd read must still contact origin when 304 omitted Cache-Control on a stored no-cache entry"
    );

    // 2. Earlier redirect hop with `Cache-Control: private` disqualifies the clean final 200.
    let pr_url = server.url("/private-redirect");
    let p1 = fetch_document(&ctx, &pr_url, &opts).await.unwrap();
    assert!(!p1.cached);
    let p2 = fetch_document(&ctx, &pr_url, &opts).await.unwrap();
    assert!(!p2.cached);
    assert_eq!(server.hits_for("/clean-final"), 2);

    // 3. Conflicting duplicate `max-age` directives fail closed (never cached).
    let cf_url = server.url("/conflicting-max-age");
    let c1 = fetch_document(&ctx, &cf_url, &opts).await.unwrap();
    assert!(!c1.cached);
    let c2 = fetch_document(&ctx, &cf_url, &opts).await.unwrap();
    assert!(!c2.cached);
    assert_eq!(server.hits_for("/conflicting-max-age"), 2);

    // 4. Revision CAS: a delayed 304 refresh cannot overwrite a newer 200 stored under the same key & generation.
    let cache = pleb::policy::PageCache::new(dir.path().to_path_buf());
    let key_for = |u: &str| {
        pleb::policy::PageCacheKey::build(&url::Url::parse(u).unwrap(), AcceptClass::Html).key_hex()
    };
    let doc_url = "https://cas.example.com/doc";
    let key = key_for(doc_url);
    let ev_old = cache_ev(Some("\"v1\""), &["no-cache"]);
    let gen0 = cache.current_generation().unwrap();
    assert!(cache
        .store(
            gen0,
            None,
            &key,
            &html_input(doc_url, b"OLD_V1"),
            &ev_old,
            1_000
        )
        .unwrap());
    let (pleb::policy::PageCacheLookup::Stale(stale_v1), gen_snap) =
        cache.lookup_with_generation(&key, 1_001).unwrap()
    else {
        panic!("expected stale v1 entry");
    };
    let ev_new = cache_ev(Some("\"v2\""), &["max-age=600"]);
    assert!(cache
        .store(
            gen_snap,
            Some(stale_v1.revision),
            &key,
            &html_input(doc_url, b"NEW_V2"),
            &ev_new,
            1_002,
        )
        .unwrap());
    // Delayed 304 for stale_v1 MUST be rejected by revision CAS!
    let ev_304 = cache_ev(Some("\"v1\""), &["max-age=600"]);
    assert!(
        matches!(
            cache
                .refresh_on_304_with_admission(gen_snap, &key, stale_v1, &ev_304, 1_003, true)
                .unwrap(),
            pleb::policy::page_cache::Refresh304Outcome::Unusable
        ),
        "delayed 304 for stale revision must not overwrite newer v2"
    );
    let (pleb::policy::PageCacheLookup::Fresh(still_v2), _) =
        cache.lookup_with_generation(&key, 1_004).unwrap()
    else {
        panic!("expected fresh v2 preserved on disk");
    };
    assert_eq!(still_v2.body, b"NEW_V2");

    // 5. Replacement 200 store with expected_revision cannot resurrect an evicted entry.
    cache
        .evict_if_matches(gen_snap, &key, still_v2.revision)
        .unwrap();
    assert!(
        !cache
            .store(
                gen_snap,
                Some(still_v2.revision),
                &key,
                &html_input(doc_url, b"ZOMBIE_200"),
                &ev_new,
                1_005,
            )
            .unwrap(),
        "replacement 200 store must not resurrect an entry evicted under the same generation"
    );
    assert!(matches!(
        cache.lookup(&key, 1_005),
        pleb::policy::PageCacheLookup::Miss
    ));

    // 6. Header-light 304 (no Cache-Control/Date/Age/Expires) preserves elapsed age instead of extending freshness.
    let hl_url = "https://cas.example.com/header-light";
    let key_hl = key_for(hl_url);
    let ev_60 = cache_ev(Some("\"hl1\""), &["max-age=60"]);
    assert!(cache
        .store(
            gen_snap,
            None,
            &key_hl,
            &html_input(hl_url, b"HEADER_LIGHT"),
            &ev_60,
            2_000
        )
        .unwrap());
    let (pleb::policy::PageCacheLookup::Stale(stale_hl), _) =
        cache.lookup_with_generation(&key_hl, 2_070).unwrap()
    else {
        panic!("expected stale entry at t=2070");
    };
    let bare_304 = cache_ev(None, &[]);
    let pleb::policy::page_cache::Refresh304Outcome::Refreshed(refreshed_hl) = cache
        .refresh_on_304_with_admission(gen_snap, &key_hl, stale_hl, &bare_304, 2_070, true)
        .unwrap()
    else {
        panic!("header-light 304 should refresh with carried age");
    };
    assert!(
        refreshed_hl.expires_at_unix <= 2_070,
        "header-light 304 must not extend freshness past now; got expires_at={}",
        refreshed_hl.expires_at_unix
    );
    // Also verify max-age=7200 (capped at 3600) cannot renew another 3600s on a bare 304.
    let cap_url = "https://cas.example.com/max-ttl-cap";
    let key_cap = key_for(cap_url);
    let ev_7200 = cache_ev(Some("\"cap1\""), &["max-age=7200"]);
    assert!(cache
        .store(
            gen_snap,
            None,
            &key_cap,
            &html_input(cap_url, b"CAP_7200"),
            &ev_7200,
            3_000
        )
        .unwrap());
    let (pleb::policy::PageCacheLookup::Stale(stale_cap), _) =
        cache.lookup_with_generation(&key_cap, 6_601).unwrap()
    else {
        panic!("expected stale entry after 3600s local cap");
    };
    let stale_cap_expires = stale_cap.expires_at_unix;
    let pleb::policy::page_cache::Refresh304Outcome::Refreshed(refreshed_cap) = cache
        .refresh_on_304_with_admission(gen_snap, &key_cap, stale_cap, &bare_304, 6_601, true)
        .unwrap()
    else {
        panic!("bare 304 should refresh bounded by stored expiry");
    };
    assert!(
        refreshed_cap.expires_at_unix <= stale_cap_expires,
        "bare 304 must not renew local 3600s max-TTL cap: stored={}, refreshed={}",
        stale_cap_expires,
        refreshed_cap.expires_at_unix
    );
}

#[tokio::test]
async fn wave3_crawl_map_fetch_page_cache_reuse_markdown_mirror_and_leaves() {
    let pdf_bytes = Arc::new(build_minimal_text_pdf(&[
        "Spec cover summary page.",
        "Page two governing latency SLA: PDF_LEAF_EVIDENCE_4419.",
    ]));
    let pdf_srv = Arc::clone(&pdf_bytes);
    let server = MockHttpServer::spawn(move |req| {
        let cacheable = |ct: &str, body: &[u8]| {
            MockHttpResponse::build("200 OK", ct, &[("Cache-Control", "public, max-age=300")], body)
        };
        match req.path.as_str() {
            "/index" => cacheable(
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Docs Index</title></head><body><main>\
                  <h1>Docs Index</h1>\
                  <a href=\"/guide\">Cacheable Guide</a>\
                  <a href=\"/spec.pdf\">Architecture PDF</a>\
                  <a href=\"/metrics.csv\">Metrics CSV</a>\
                  </main></body></html>",
            ),
            "/guide" => cacheable(
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Guide</title></head><body><main>\
                  <h1>Cacheable Guide</h1><p>Shared representation across map, crawl, and fetch.</p>\
                  </main></body></html>",
            ),
            "/mirror-index" => cacheable(
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Mirror Page</title>\
                  <link rel=\"alternate\" type=\"text/markdown\" href=\"/mirror-index.md\">\
                  </head><body><nav><a href=\"/nav-only-child\">Sidebar Nav Child</a></nav>\
                  <main><p>HTML shell with sidebar navigation.</p></main></body></html>",
            ),
            "/mirror-index.md" => cacheable(
                "text/markdown; charset=utf-8",
                b"# Clean Mirror Content\n\nMirror body deliberately omits sidebar nav links.\n",
            ),
            "/nav-only-child" => cacheable(
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Nav Child</title></head><body><main>\
                  <p>Discovered exclusively from navigational HTML before Markdown mirror substitution.</p>\
                  </main></body></html>",
            ),
            "/spec.pdf" => cacheable("application/pdf", &pdf_srv),
            "/metrics.csv" => cacheable("text/csv; charset=utf-8", b"region,p99_ms\nus-west,37\neu-central,52\n"),
            _ => MockHttpResponse::build("404 Not Found", "", &[], b"missing"),
        }
    })
    .await;
    let base = server.base_url();

    let dir = TempStateDir::new();
    let mut cfg = test_runtime_config(dir.path());
    cfg.allow_local_page_cache_for_tests = true;
    cfg.pdf_worker_executable = Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb")));
    let ctx = RuntimeContext::new(cfg).unwrap();

    // 1. Anonymous map -> crawl -> fetch shares ONE origin body read for /index and /guide,
    //    and inventories /spec.pdf + /metrics.csv without downloading their bytes.
    let map_res = map(
        &ctx,
        &format!("{base}/index"),
        MapOptions {
            limit: 20,
            use_sitemap: false,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(server.hits_for("/index"), 1);
    assert_eq!(server.hits_for("/guide"), 1);
    assert_eq!(server.hits_for("/spec.pdf"), 0);
    assert_eq!(server.hits_for("/metrics.csv"), 0);
    assert_eq!(map_res.document_leaves.len(), 2);
    assert_eq!(map_res.document_leaves[0].kind, DocumentLeafKind::Pdf);
    assert_eq!(map_res.document_leaves[1].kind, DocumentLeafKind::Csv);

    let crawl_res = crawl(&ctx, &format!("{base}/index"), crawl_opts(1, 10, false))
        .await
        .unwrap();
    assert_eq!(crawl_res.pages.len(), 2);
    assert!(
        crawl_res.pages[0].cached,
        "crawl seed should hit page-cache populated by map"
    );
    assert!(
        crawl_res.pages[1].cached,
        "crawl child should hit page-cache populated by map"
    );
    assert_eq!(server.hits_for("/index"), 1);
    assert_eq!(server.hits_for("/guide"), 1);
    assert_eq!(server.hits_for("/spec.pdf"), 0);
    assert_eq!(server.hits_for("/metrics.csv"), 0);

    let follow_guide = fetch_document(&ctx, &format!("{base}/guide"), &FetchOptions::default())
        .await
        .unwrap();
    assert!(
        follow_guide.cached,
        "follow-up fetch must hit shared page-cache"
    );
    assert_eq!(server.hits_for("/guide"), 1);

    // 2. Follow-up fetch reads a named PDF page and known CSV cell discovered during inventory.
    let pdf_page2 = fetch_document(
        &ctx,
        &map_res.document_leaves[0].url,
        &FetchOptions {
            respect_robots: false,
            extract: ExtractOptions {
                sections: vec!["Page 2".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(pdf_page2.content_outcome, ContentOutcome::Complete);
    assert!(pdf_page2.content.contains("PDF_LEAF_EVIDENCE_4419"));
    assert!(!pdf_page2.content.contains("Spec cover summary page"));
    assert_eq!(server.hits_for("/spec.pdf"), 1);

    let csv_out = fetch_document(
        &ctx,
        &map_res.document_leaves[1].url,
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(csv_out.content.contains("us-west"));
    assert!(csv_out.content.contains("37"));
    assert_eq!(server.hits_for("/metrics.csv"), 1);

    // 3. Opt-in `include_document_leaves: true` reads PDF + CSV directly inside crawl (hitting cache!).
    let crawl_with_leaves = crawl(
        &ctx,
        &format!("{base}/index"),
        CrawlOptions {
            include_document_leaves: true,
            ..crawl_opts(1, 10, false)
        },
    )
    .await
    .unwrap();
    assert_eq!(crawl_with_leaves.pages.len(), 4);
    let pdf_crawl_page = crawl_with_leaves
        .pages
        .iter()
        .find(|p| p.url.ends_with("/spec.pdf"))
        .expect("PDF leaf collected when include_document_leaves=true");
    assert!(pdf_crawl_page.content.contains("PDF_LEAF_EVIDENCE_4419"));
    assert!(pdf_crawl_page.cached);
    let csv_crawl_page = crawl_with_leaves
        .pages
        .iter()
        .find(|p| p.url.ends_with("/metrics.csv"))
        .expect("CSV leaf collected when include_document_leaves=true");
    assert!(csv_crawl_page.content.contains("eu-central"));
    assert!(csv_crawl_page.cached);
    assert_eq!(server.hits_for("/spec.pdf"), 1);
    assert_eq!(server.hits_for("/metrics.csv"), 1);

    // 4. Navigational HTML links are preserved during Markdown mirror negotiation.
    let mirror_url = format!("{base}/mirror-index");
    let mirror_crawl = crawl(&ctx, &mirror_url, crawl_opts(1, 5, false))
        .await
        .unwrap();
    assert_eq!(mirror_crawl.pages.len(), 2);
    assert_eq!(mirror_crawl.pages[0].strategy, "markdown_mirror");
    assert_eq!(
        mirror_crawl.pages[0].representation_url.as_deref(),
        Some(format!("{base}/mirror-index.md").as_str())
    );
    assert!(mirror_crawl.pages[0]
        .content
        .contains("Clean Mirror Content"));
    assert_eq!(mirror_crawl.pages[1].url, format!("{base}/nav-only-child"));
    assert!(mirror_crawl.pages[1]
        .content
        .contains("navigational HTML before Markdown mirror substitution"));
    assert_eq!(server.hits_for("/mirror-index"), 1);
    assert_eq!(server.hits_for("/mirror-index.md"), 1);
    assert_eq!(server.hits_for("/nav-only-child"), 1);

    // Follow-up fetch of /mirror-index hits cached markdown_mirror with zero extra origin reads.
    let mirror_follow = fetch_document(
        &ctx,
        &mirror_url,
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(mirror_follow.cached);
    assert_eq!(mirror_follow.strategy, "markdown_mirror");
    assert_eq!(server.hits_for("/mirror-index"), 1);
    assert_eq!(server.hits_for("/mirror-index.md"), 1);

    let warm_crawl = |context| {
        crawl(
            context,
            &mirror_url,
            CrawlOptions {
                respect_robots: false,
                ..Default::default()
            },
        )
    };
    let warm = warm_crawl(&ctx).await.unwrap();
    assert!(warm.pages[0].cached);
    assert_eq!(
        warm.pages.iter().map(|page| &page.url).collect::<Vec<_>>(),
        mirror_crawl
            .pages
            .iter()
            .map(|page| &page.url)
            .collect::<Vec<_>>()
    );
    let fetch_first_dir = TempStateDir::new();
    let fetch_first = cache_ctx(&fetch_first_dir);
    fetch_document(&fetch_first, &mirror_url, &FetchOptions::default())
        .await
        .unwrap();
    let warm = warm_crawl(&fetch_first).await.unwrap();
    assert!(warm.pages[0].cached);
    assert_eq!(warm.pages[1].url, format!("{base}/nav-only-child"));
    let literal = FetchOptions {
        source: pleb::policy::SourceMode::Literal,
        ..Default::default()
    };
    let html = fetch_document(&fetch_first, &mirror_url, &literal)
        .await
        .unwrap();
    assert_ne!(html.strategy, "markdown_mirror");
    let literal_dir = TempStateDir::new();
    let literal_first = cache_ctx(&literal_dir);
    let html = fetch_document(&literal_first, &mirror_url, &literal)
        .await
        .unwrap();
    assert_ne!(html.strategy, "markdown_mirror");
    let auto = fetch_document(&literal_first, &mirror_url, &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(auto.strategy, "markdown_mirror");
}

#[tokio::test]
async fn wave3_crawl_cache_inverse_security_guards() {
    let no_store_hits = Arc::new(AtomicUsize::new(0));
    let disallow_robots = Arc::new(AtomicBool::new(false));
    let ns_h = Arc::clone(&no_store_hits);
    let dis_r = Arc::clone(&disallow_robots);
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok(
            "text/plain",
            if dis_r.load(Ordering::SeqCst) {
                "User-agent: *\nDisallow: /robots-guarded\n"
            } else {
                "User-agent: *\nAllow: /\n"
            },
        ),
        "/no-store" => {
            let n = ns_h.fetch_add(1, Ordering::SeqCst) + 1;
            html_cc(
                "no-store",
                format!("<html><body><main><p>No-store generation {n}</p></main></body></html>"),
            )
        }
        "/cookie-redirect" => MockHttpResponse::build(
            "302 Found",
            "",
            &[
                ("Location", &format!("{}/cookie-target", req.base_url)),
                ("Set-Cookie", "sid=ephemeral; Path=/"),
            ],
            b"",
        ),
        "/cookie-target" => html_cc(
            "public, max-age=300",
            "<html><body><main><p>Redirect target after Set-Cookie hop.</p></main></body></html>",
        ),
        "/alias" => MockHttpResponse::redirect("302 Found", "/robots-guarded-hop"),
        "/robots-guarded-hop" => MockHttpResponse::redirect("302 Found", "/cookie-target"),
        "/robots-guarded" => html_cc(
            "public, max-age=300",
            "<html><body><main><p>Robots-checked cached body.</p></main></body></html>",
        ),
        "/auth-only" => html_cc(
            "public, max-age=300",
            "<html><body><main><p>Private authenticated payload.</p></main></body></html>",
        ),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b"missing"),
    })
    .await;
    let base = server.base_url();
    let localhost_base = server.localhost_url();
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let no_robots = FetchOptions {
        respect_robots: false,
        ..Default::default()
    };

    // 1. `no-store` is never served from cache across crawl -> fetch.
    let ns_crawl = crawl(&ctx, &format!("{base}/no-store"), crawl_opts(0, 1, false))
        .await
        .unwrap();
    assert!(!ns_crawl.pages[0].cached);
    let ns_fetch = fetch_document(&ctx, &format!("{base}/no-store"), &no_robots)
        .await
        .unwrap();
    assert!(!ns_fetch.cached);
    assert_eq!(no_store_hits.load(Ordering::SeqCst), 2);

    // 2. Redirect hop with Set-Cookie never admits entry to page-cache.
    let sc_crawl = crawl(
        &ctx,
        &format!("{base}/cookie-redirect"),
        crawl_opts(0, 1, false),
    )
    .await
    .unwrap();
    assert!(!sc_crawl.pages[0].cached);
    let sc_fetch = fetch_document(&ctx, &format!("{base}/cookie-redirect"), &no_robots)
        .await
        .unwrap();
    assert!(!sc_fetch.cached);
    assert_eq!(server.hits_for("/cookie-redirect"), 2);

    let alias = format!("{base}/alias");
    fetch_document(&ctx, &alias, &FetchOptions::default())
        .await
        .unwrap();
    assert!(
        fetch_document(&ctx, &alias, &FetchOptions::default())
            .await
            .unwrap()
            .cached
    );

    // 3. Post-crawl robots.txt disallow blocks follow-up fetch even when cached.
    let rg_crawl = crawl(
        &ctx,
        &format!("{base}/robots-guarded"),
        crawl_opts(0, 1, true),
    )
    .await
    .unwrap();
    assert_eq!(rg_crawl.pages.len(), 1);
    assert_eq!(server.hits_for("/robots-guarded"), 1);

    disallow_robots.store(true, Ordering::SeqCst);
    let yes_robots = FetchOptions {
        respect_robots: true,
        ..Default::default()
    };
    let err = fetch_document(&ctx, &alias, &yes_robots).await.unwrap_err();
    assert!(
        matches!(&err, FetchError::RobotsDisallowed { url, .. } if url.ends_with("/robots-guarded-hop")),
        "expected RobotsDisallowed on /robots-guarded-hop, got {err:?}"
    );
    let blocked = fetch_document(&ctx, &format!("{base}/robots-guarded"), &yes_robots)
        .await
        .unwrap_err();
    assert!(matches!(blocked, FetchError::RobotsDisallowed { .. }));

    // 4. Authenticated crawl never reads or writes page-cache.
    let auth_dir = TempStateDir::new();
    let pin = CookieDomainPin::parse("localhost").unwrap();
    let jar = PinnedCookieJar::from_json_bytes(
        br#"{"cookies":[{"name":"sid","value":"auth-tok","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
        pin,
    )
    .unwrap();
    let mut auth_cfg = test_runtime_config(auth_dir.path());
    auth_cfg.allow_local_page_cache_for_tests = true;
    let auth_ctx = RuntimeContext::new_authenticated(auth_cfg, jar, None).unwrap();
    let a1 = crawl(
        &auth_ctx,
        &format!("{localhost_base}/auth-only"),
        crawl_opts(0, 1, false),
    )
    .await
    .unwrap();
    assert!(!a1.pages[0].cached);
    let a2 = fetch_document(
        &auth_ctx,
        &format!("{localhost_base}/auth-only"),
        &no_robots,
    )
    .await
    .unwrap();
    assert!(!a2.cached);
    assert_eq!(server.hits_for("/auth-only"), 2);
    assert_eq!(
        page_cache_stats(auth_dir.path()).entries,
        0,
        "authenticated crawl must write zero page-cache entries"
    );
}

#[test]
fn refresh_304_declines_only_for_a_live_cacheable_revision() {
    use pleb::policy::page_cache::Refresh304Outcome;
    use pleb::policy::{PageCache, PageCacheLookup};

    let state = TempStateDir::new();
    let cache = PageCache::new(state.path().to_path_buf());
    let key = "a".repeat(64);
    let generation = cache.current_generation().unwrap();
    let mut input = cache_input(
        "https://example.com/document",
        "text/markdown",
        "reqwest",
        b"old body",
    );
    let original = cache_ev(Some("\"original\""), &["no-cache"]);
    let cacheable_304 = cache_ev(None, &["max-age=3600"]);
    let disqualifying_304 = cache_ev(None, &["no-store"]);
    assert!(cache
        .store(generation, None, &key, &input, &original, 1)
        .unwrap());
    let PageCacheLookup::Stale(old) = cache.lookup(&key, 2) else {
        panic!("expected the original revision");
    };
    assert!(matches!(
        cache
            .refresh_on_304_with_admission(generation, &key, old.clone(), &cacheable_304, 2, false)
            .unwrap(),
        Refresh304Outcome::AdmissionDeclined
    ));
    assert!(
        matches!(cache.lookup(&key, 2), PageCacheLookup::Stale(entry) if entry.revision == old.revision)
    );

    input.body = b"new body";
    assert!(cache
        .store(generation, Some(old.revision), &key, &input, &original, 2)
        .unwrap());
    let PageCacheLookup::Stale(new) = cache.lookup(&key, 3) else {
        panic!("expected the replacement revision");
    };
    for evidence in [&cacheable_304, &disqualifying_304] {
        assert!(matches!(
            cache
                .refresh_on_304_with_admission(generation, &key, old.clone(), evidence, 3, false)
                .unwrap(),
            Refresh304Outcome::Unusable
        ));
        assert!(
            matches!(cache.lookup(&key, 3), PageCacheLookup::Stale(entry) if entry.revision == new.revision)
        );
    }

    assert!(matches!(
        cache
            .refresh_on_304_with_admission(
                generation,
                &key,
                new.clone(),
                &disqualifying_304,
                3,
                false
            )
            .unwrap(),
        Refresh304Outcome::Unusable
    ));
    assert!(matches!(cache.lookup(&key, 3), PageCacheLookup::Miss));
    assert!(matches!(
        cache
            .refresh_on_304_with_admission(generation, &key, new, &cacheable_304, 3, false)
            .unwrap(),
        Refresh304Outcome::Unusable
    ));
}

#[tokio::test]
async fn verified_public_entry_replays_in_cli_and_both_mcp_shapes() {
    cross_policy_replay(true).await;
}
#[tokio::test]
async fn unverified_cli_entry_replays_only_in_ordinary_mcp_single() {
    cross_policy_replay(false).await;
}
async fn cross_policy_replay(verified: bool) {
    use pleb::policy::page_cache::{now_unix_secs, PageCacheKey};
    use serde_json::json;

    let dir = TempStateDir::new();
    let context = || RuntimeContext::new(test_runtime_config(dir.path())).unwrap();
    let url = "https://cache-replay.invalid/page";
    let key = PageCacheKey::build(&url::Url::parse(url).unwrap(), AcceptClass::Html).key_hex();
    let cli = context();
    let body = format!(
        "<html><body><main><h1>Offline replay</h1>{}<p>Last paragraph.</p></main></body></html>",
        "<p>Public cache entry for testing shared decoded bytes.</p>".repeat(450)
    );
    assert!(cli
        .page_cache
        .store(
            cli.page_cache.current_generation().unwrap(),
            None,
            &key,
            &cache_input(url, "text/html", "cronet", body.as_bytes()),
            &HttpCacheEvidence {
                cache_evidence_complete: true,
                anonymous_cache_request: true,
                verified_public_egress: verified,
                markdown_discovery_checked: true,
                vary: vec!["Authorization, Accept-Encoding".into()],
                ..Default::default()
            },
            now_unix_secs(),
        )
        .unwrap());
    drop(cli);

    // Replay through the actual CLI, then through both MCP request shapes.
    let batch = |flags: &[&str]| {
        let output = PlebCmd::new(dir.path())
            .with_state_dir_flag()
            .args(["fetch", "--no-daemon"])
            .args(flags.iter().copied())
            .args([url, &format!("{url}#again")])
            .output();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let plain = batch(&[]);
    assert_eq!(
        plain
            .matches("> Status: 200 | Strategy: cronet | Bytes: ")
            .count(),
        2
    );
    assert_eq!(plain.matches(" | Cached: true | Next-Offset: ").count(), 2);
    assert_eq!(plain.matches(" | Truncated: true").count(), 2);
    let triple = batch(&[&format!("{url}#third")]);
    assert_eq!(triple.matches(" | Truncated: true").count(), 3);
    assert!(triple.len() < 40 * 1024);
    assert!((31_000..33_000).contains(&plain.len()));
    assert!(!plain.contains("Last paragraph."));
    assert!(batch(&["--max-bytes", "512"]).len() < 1600);
    let capped = batch(&["--jsonl"]);
    assert!(capped.len() <= 32 * 1024 && !capped.contains("Last paragraph."));
    assert_eq!(capped.lines().count(), 2);
    for row in capped.lines() {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(row).unwrap()["truncated"],
            true
        );
    }
    for flags in [
        &["--scope", "full"][..],
        &["--json"],
        &["--jsonl", "--max-bytes", "65536"],
    ] {
        let full = batch(flags);
        assert_eq!(full.matches("Last paragraph.").count(), 2, "{flags:?}");
    }

    let mut mcp = McpTestClient::spawn_io(Arc::new(context()));
    mcp.initialize(1, "2025-06-18").await;
    for args in [json!({"url": url}), json!({"urls": [url]})] {
        let reply = mcp
            .send(&mcp_tool_call(2, "pleb_fetch", args.clone()))
            .await;
        let is_batch = args.get("urls").is_some();
        let structured = page_meta(&reply["result"]);
        let (entry, text) = if is_batch {
            (&structured["items"][0], page_texts(&reply["result"])[0])
        } else {
            (&structured, page_text(&reply["result"]))
        };
        if !verified && is_batch {
            assert!(
                entry["ok"] == false
                    && entry["error"].is_string()
                    && entry.get("cached").is_none()
                    && !text.contains("Offline replay"),
                "{reply}"
            );
            continue;
        }
        assert!(
            entry["cached"] == true && text.contains("Offline replay"),
            "{reply}"
        );
    }
    if verified {
        for projection in [
            json!({"focus": "absent"}),
            json!({"outline": true}),
            json!({"sections": ["missing"]}),
        ] {
            let mut args = json!({"urls": [url], "max_bytes": 8});
            args.as_object_mut()
                .unwrap()
                .extend(projection.as_object().unwrap().clone());
            let reply = mcp.send(&mcp_tool_call(3, "pleb_fetch", args)).await;
            let entry = &page_meta(&reply["result"])["items"][0];
            assert!(
                entry["truncated"] == true && entry.get("next_offset").is_none(),
                "{reply}"
            );
            assert!(!reply.to_string().contains("next_offset"));
        }
    }
    mcp.shutdown().await.unwrap();
}

#[test]
fn page_cache_rejects_v2_future_v99_and_corrupted_records_to_safe_miss() {
    use pleb::fetch::sha256_hex;
    use pleb::policy::{PageCache, PageCacheKey, PageCacheLookup};
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new();
    let cache_dir = dir.join("page-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let url = url::Url::parse("https://upgrade.example.com/guide").unwrap();
    let key_hex = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
    let entry_path = cache_dir.join(format!("{key_hex}.plebcache"));
    let cache = PageCache::new(dir.path().to_path_buf());

    let write_framed = |header_json: &[u8], body: &[u8]| {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"PLEBPGC1");
        payload.extend_from_slice(&(header_json.len() as u32).to_be_bytes());
        payload.extend_from_slice(header_json);
        payload.extend_from_slice(body);
        let digest = sha256_hex(&payload);
        let trailer = (0..32)
            .map(|i| u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).unwrap())
            .collect::<Vec<u8>>();
        payload.extend_from_slice(&trailer);
        dir.write_private_file(format!("page-cache/{key_hex}.plebcache"), payload);
    };

    // 1. Legacy schema_version 2, 3, 4, and 5 records fail safely to Miss (v6 invalidated pre-br entries).
    let body = b"<html><body>old legacy record</body></html>";
    let mut legacy_hdr = serde_json::json!({
        "schema_version": 2, "revision": 1, "key_hex": key_hex,
        "request_url": url.as_str(), "final_url": url.as_str(),
        "status_code": 200, "strategy": "reqwest", "content_outcome": "complete",
        "etag": "\"legacy\"", "body_len": body.len(), "body_sha256": sha256_hex(body),
        "stored_at_unix": 1000, "expires_at_unix": 9999999999u64
    });
    for legacy_version in [2u32, 3u32, 4u32, 5u32] {
        legacy_hdr["schema_version"] = serde_json::json!(legacy_version);
        write_framed(&serde_json::to_vec(&legacy_hdr).unwrap(), body);
        assert!(
            matches!(cache.lookup(&key_hex, 1005), PageCacheLookup::Miss),
            "legacy schema_version {legacy_version} must fail closed to Miss"
        );
    }

    // 2. Future schema_version 99 record fails safely to Miss.
    let mut v99_hdr = legacy_hdr.clone();
    v99_hdr["schema_version"] = serde_json::json!(99);
    write_framed(&serde_json::to_vec(&v99_hdr).unwrap(), body);
    assert!(matches!(
        cache.lookup(&key_hex, 1005),
        PageCacheLookup::Miss
    ));

    // 3. A corrupted record, or one a power loss left empty or cut off, is a Miss and is removed.
    let evidence = cache_ev(None, &["max-age=600"]);
    let stored = html_input(url.as_str(), body);
    let generation = cache.current_generation().unwrap();
    assert!(cache
        .store(generation, None, &key_hex, &stored, &evidence, 1000)
        .unwrap());
    assert!(matches!(
        cache.lookup(&key_hex, 1005),
        PageCacheLookup::Fresh(_)
    ));
    let whole = std::fs::read(&entry_path).unwrap();
    for damaged in [
        b"PLEBPGC1\x00\x00\x00\x99corrupt".as_slice(),
        b"",
        &whole[..whole.len() / 2],
        &whole[..whole.len() - 1],
    ] {
        dir.write_private_file(format!("page-cache/{key_hex}.plebcache"), damaged);
        assert!(matches!(
            cache.lookup(&key_hex, 1005),
            PageCacheLookup::Miss
        ));
        assert!(!entry_path.exists(), "{} bytes", damaged.len());
    }
}

#[tokio::test]
async fn negotiate_406_fallback_clears_stale_markdown_conditional_validators() {
    let md_hits = Arc::new(AtomicUsize::new(0));
    let html_hits = Arc::new(AtomicUsize::new(0));
    let saw_validators_on_md_reval = Arc::new(AtomicBool::new(false));
    let saw_validators_on_html_fallback = Arc::new(AtomicBool::new(false));
    let (md_c, html_c, saw_md_c, saw_html_c) = (
        Arc::clone(&md_hits),
        Arc::clone(&html_hits),
        Arc::clone(&saw_validators_on_md_reval),
        Arc::clone(&saw_validators_on_html_fallback),
    );
    let server = MockHttpServer::spawn(move |req| {
        if req.path != "/article" {
            return MockHttpResponse::build("404 Not Found", "", &[], b"");
        }
        let has_cond = req.header("if-modified-since").is_some() || req.header("if-none-match").is_some();
        if req.accepts("text/markdown") {
            let hit = md_c.fetch_add(1, Ordering::SeqCst) + 1;
            if hit == 1 {
                MockHttpResponse::build(
                    "200 OK",
                    "text/markdown; charset=utf-8",
                    &[
                        ("Vary", "Accept"),
                        ("Cache-Control", "max-age=0"),
                        ("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
                        ("ETag", "\"md-v1\""),
                    ],
                    b"# Stale Negotiated Markdown\n\nCached markdown variant.",
                )
            } else {
                if has_cond {
                    saw_md_c.store(true, Ordering::SeqCst);
                }
                MockHttpResponse::build("406 Not Acceptable", "", &[], b"")
            }
        } else {
            html_c.fetch_add(1, Ordering::SeqCst);
            if has_cond {
                saw_html_c.store(true, Ordering::SeqCst);
                // Simulate origin honoring erroneous conditional validators with 304.
                MockHttpResponse::build("304 Not Modified", "", &[("Vary", "Accept")], b"")
            } else {
                html_utf8_cc(
                    "max-age=60",
                    &[("Vary", "Accept")],
                    "<!doctype html><html><head><title>Fresh HTML</title></head><body><main><h1>Fresh HTML Fallback</h1><p>Returned after 406 without stale validators.</p></main></body></html>",
                )
            }
        }
    })
    .await;

    let url = server.url("/article");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        source: pleb::policy::SourceMode::Negotiate,
        ..cronet_opts()
    };

    // 1. First fetch caches the negotiated Markdown entry with max-age=0 + validators.
    let first = fetch_document(&ctx, &url, &opts).await.unwrap();
    assert!(!first.cached);
    assert!(first.content.contains("Stale Negotiated Markdown"));
    assert_eq!(md_hits.load(Ordering::SeqCst), 1);

    // 2. Second fetch sends validators with Markdown Accept -> 406 -> retries HTML unconditionally.
    let second = fetch_document(&ctx, &url, &opts).await.unwrap();
    assert!(
        !second.cached,
        "HTML fallback after 406 must not replay stale Markdown"
    );
    assert!(
        second.content.contains("Fresh HTML Fallback"),
        "expected fresh HTML fallback body, got: {}",
        second.content
    );
    assert!(!second.content.contains("Stale Negotiated Markdown"));
    assert!(
        saw_validators_on_md_reval.load(Ordering::SeqCst),
        "initial stale Markdown revalidation should send conditional validators"
    );
    assert!(
        !saw_validators_on_html_fallback.load(Ordering::SeqCst),
        "406 HTML fallback must clear If-Modified-Since and If-None-Match"
    );
    assert_eq!(md_hits.load(Ordering::SeqCst), 2);
    assert_eq!(html_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn redirect_hop_freshness_bounds_and_stale_redirect_origin_revalidation() {
    use pleb::policy::page_cache::now_unix_secs;
    use pleb::policy::{PageCacheKey, PageCacheLookup};

    let (lp2, lsp2, lzp2, ldp2) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let v1_conditional_hits = Arc::new(AtomicUsize::new(0));
    let (lp2_s, lsp2_s, lzp2_s, ldp2_s, v1ch_s) = (
        Arc::clone(&lp2),
        Arc::clone(&lsp2),
        Arc::clone(&lzp2),
        Arc::clone(&ldp2),
        Arc::clone(&v1_conditional_hits),
    );
    let redir_cc = |flag: &AtomicBool, v2_loc: &str, v1_loc: &str, extra: &[(&str, &str)]| {
        let mut headers = vec![(
            "Location",
            if flag.load(Ordering::SeqCst) {
                v2_loc
            } else {
                v1_loc
            },
        )];
        headers.extend_from_slice(extra);
        MockHttpResponse::build("302 Found", "", &headers, b"")
    };
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/latest" => redir_cc(&lp2_s, "/v2", "/v1-no-cache", &[("Cache-Control", "no-cache")]),
        "/latest-zero" => redir_cc(&lzp2_s, "/v2", "/v1-zero", &[("Cache-Control", "max-age=0")]),
        "/latest-short" => redir_cc(&lsp2_s, "/v2", "/v1-short", &[("Cache-Control", "max-age=1")]),
        "/latest-delayed" => redir_cc(
            &ldp2_s,
            "/v2-fast",
            "/v1-slow",
            &[("Cache-Control", "max-age=2, must-revalidate"), ("Age", "1")],
        ),
        "/v1-slow" => html_utf8_cc(
            "public, max-age=600",
            &[("ETag", "\"v1-slow\"")],
            "<html><head><title>Release V1 Slow</title></head><body><main><h1>Release V1 Slow</h1><p>Slow version one body.</p></main></body></html>",
        )
        .delay(Duration::from_millis(1200)),
        "/v2-fast" => html_utf8_cc(
            "public, max-age=600",
            &[("ETag", "\"v2-fast\"")],
            "<html><head><title>Release V2 Fast</title></head><body><main><h1>Release V2 Fast</h1><p>Fast version two body.</p></main></body></html>",
        ),
        "/v1-no-cache" | "/v1-zero" | "/v1-short" if req.header("if-none-match").is_some() => {
            v1ch_s.fetch_add(1, Ordering::SeqCst);
            MockHttpResponse::build(
                "304 Not Modified",
                "",
                &[("ETag", "\"v1\""), ("Cache-Control", "public, max-age=600")],
                b"",
            )
        }
        "/v1-no-cache" | "/v1-zero" | "/v1-short" => html_utf8_cc(
            "public, max-age=600",
            &[("ETag", "\"v1\"")],
            "<html><head><title>Release V1</title></head><body><main><h1>Release V1</h1><p>Old version one body.</p></main></body></html>",
        ),
        "/v2" => html_utf8_cc(
            "public, max-age=600",
            &[("ETag", "\"v2\"")],
            "<html><head><title>Release V2</title></head><body><main><h1>Release V2</h1><p>New version two body.</p></main></body></html>",
        ),
        _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
    })
    .await;

    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        respect_robots: false,
        ..cronet_opts()
    };
    let key_for =
        |u: &str| PageCacheKey::build(&url::Url::parse(u).unwrap(), AcceptClass::Html).key_hex();

    // Case 1: `/latest` -> 302 Cache-Control: no-cache -> `/v1-no-cache` (200 max-age=600, ETag "v1").
    let latest_url = server.url("/latest");
    let first = fetch_document(&ctx, &latest_url, &opts).await.unwrap();
    assert!(!first.cached);
    assert!(first.final_url.ends_with("/v1-no-cache"));
    assert!(first.content.contains("Old version one body."));
    assert!(
        matches!(
            ctx.page_cache
                .lookup(&key_for(&latest_url), now_unix_secs()),
            PageCacheLookup::Miss
        ),
        "no-cache redirect hop must prevent admitting /v1 under /latest"
    );

    lp2.store(true, Ordering::SeqCst);
    let second = fetch_document(&ctx, &latest_url, &opts).await.unwrap();
    assert!(!second.cached);
    assert!(
        second.final_url.ends_with("/v2"),
        "expected /v2 after /latest switched, got {}",
        second.final_url
    );
    assert!(second.content.contains("New version two body."));
    assert_eq!(server.hits_for("/latest"), 2);
    assert_eq!(v1_conditional_hits.load(Ordering::SeqCst), 0);

    // Case 2a: `/latest-zero` -> 302 Cache-Control: max-age=0 -> `/v1-zero`.
    let latest_zero_url = server.url("/latest-zero");
    let z1 = fetch_document(&ctx, &latest_zero_url, &opts).await.unwrap();
    assert!(z1.final_url.ends_with("/v1-zero"));
    assert!(
        matches!(
            ctx.page_cache
                .lookup(&key_for(&latest_zero_url), now_unix_secs()),
            PageCacheLookup::Miss
        ),
        "max-age=0 redirect hop must prevent admitting /v1 under /latest-zero"
    );
    lzp2.store(true, Ordering::SeqCst);
    let z2 = fetch_document(&ctx, &latest_zero_url, &opts).await.unwrap();
    assert!(!z2.cached);
    assert!(
        z2.final_url.ends_with("/v2"),
        "expected /v2 after /latest-zero switched, got {}",
        z2.final_url
    );
    assert!(z2.content.contains("New version two body."));
    assert_eq!(v1_conditional_hits.load(Ordering::SeqCst), 0);

    // Case 2b: `/latest-short` -> 302 Cache-Control: max-age=1 -> `/v1-short`.
    let latest_short_url = server.url("/latest-short");
    let s1 = fetch_document(&ctx, &latest_short_url, &opts)
        .await
        .unwrap();
    assert!(!s1.cached);
    assert!(s1.final_url.ends_with("/v1-short"));

    let stored_expires_at = match ctx.page_cache.lookup(&key_for(&latest_short_url), 0) {
        PageCacheLookup::Fresh(entry) => {
            assert!(
                entry.expires_at_unix <= entry.stored_at_unix + 1,
                "intermediate max-age=1 must cap stored TTL (stored={}, expires={})",
                entry.stored_at_unix,
                entry.expires_at_unix
            );
            entry.expires_at_unix
        }
        other => panic!("expected cached /latest-short entry bounded to 1s, got {other:?}"),
    };

    lsp2.store(true, Ordering::SeqCst);
    let v1_hits_before = server.hits_for("/v1-no-cache")
        + server.hits_for("/v1-zero")
        + server.hits_for("/v1-short");
    while now_unix_secs() < stored_expires_at {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let s2 = fetch_document(&ctx, &latest_short_url, &opts)
        .await
        .unwrap();
    assert!(!s2.cached);
    assert!(
        s2.final_url.ends_with("/v2"),
        "stale redirected entry must re-fetch /latest-short and observe /v2, got {}",
        s2.final_url
    );
    assert!(s2.content.contains("New version two body."));
    assert_eq!(server.hits_for("/latest-short"), 2);
    let v1_hits_after = server.hits_for("/v1-no-cache")
        + server.hits_for("/v1-zero")
        + server.hits_for("/v1-short");
    assert_eq!(
        v1_hits_after, v1_hits_before,
        "stale redirected entry must never contact old /v1 target directly"
    );
    assert_eq!(v1_conditional_hits.load(Ordering::SeqCst), 0);
    assert_eq!(server.hits_for("/v2"), 3);

    // Case 3: `/latest-delayed` -> 302 max-age=2, must-revalidate, Age: 1 -> `/v1-slow` (1200ms).
    let latest_delayed_url = server.url("/latest-delayed");
    let d1 = fetch_document(&ctx, &latest_delayed_url, &opts)
        .await
        .unwrap();
    assert!(!d1.cached);
    assert!(d1.final_url.ends_with("/v1-slow"));
    assert!(d1.content.contains("Slow version one body."));
    assert!(
        matches!(
            ctx.page_cache
                .lookup(&key_for(&latest_delayed_url), now_unix_secs()),
            PageCacheLookup::Miss
        ),
        "slow destination exhausting redirect's absolute deadline must prevent admitting /v1-slow"
    );

    ldp2.store(true, Ordering::SeqCst);
    let d2 = fetch_document(&ctx, &latest_delayed_url, &opts)
        .await
        .unwrap();
    assert!(!d2.cached);
    assert!(
        d2.final_url.ends_with("/v2-fast"),
        "expected /v2-fast immediately after /latest-delayed switched, got {}",
        d2.final_url
    );
    assert!(d2.content.contains("Fast version two body."));
    assert_eq!(server.hits_for("/latest-delayed"), 2);
    assert_eq!(server.hits_for("/v1-slow"), 1);
    assert_eq!(server.hits_for("/v2-fast"), 1);
}

#[test]
fn multi_hop_monotonic_reduction_and_three_custody_owners_stay_independent() {
    use pleb::calendar::parse_http_date_unix;
    use pleb::http_evidence::{
        classify_hop_evidence_refusal, classify_single_hop_refusal, explicit_hop_deadline_unix,
        PublicCaptureRefusal,
    };
    use pleb::policy::page_cache::{evaluate_admission_expiry, PageCache, PageCacheKey};
    use pleb::policy::PageCacheLookup;

    // 1. Three-hop monotonic reduction with fixed receipt times.
    let mut hop1 = HttpCacheEvidence::hop_accumulator(true);
    hop1.capture_header_at("Set-Cookie", "sid=secret-1", 10_000);
    hop1.capture_header_at("Cache-Control", "no-store, max-age=120", 10_000);
    hop1.capture_header_at("ETag", "\"hop1\"", 10_000);
    hop1.redirect_urls.push("https://example.org/step1".into());

    let mut hop2 = HttpCacheEvidence::hop_accumulator(true);
    hop2.capture_header_at("Cache-Control", "max-age=1, max-age=2", 10_004);
    hop2.capture_header_at("ETag", "\"hop2\"", 10_004);
    hop2.redirect_urls.push("https://example.org/step2".into());
    hop2.merge_hop_at(&hop1, 10_000);

    let mut hop3 = HttpCacheEvidence::hop_accumulator(true);
    hop3.capture_header_at("Cache-Control", "public, max-age=600", 10_009);
    hop3.capture_header_at("ETag", "\"hop3\"", 10_009);
    hop3.capture_header_at("Last-Modified", "Sun, 06 Nov 1994 08:49:37 GMT", 10_009);
    hop3.redirect_urls.push("https://example.org/step3".into());
    hop3.merge_hop_at(&hop2, 10_004);

    assert_eq!(hop3.first_refusal, Some(PublicCaptureRefusal::SetCookie));
    assert!(hop3.had_set_cookie_any_hop);
    assert!(hop3.any_no_store);
    assert!(hop3.has_no_store_any_hop());
    assert!(hop3.disqualified_any_hop);
    assert_eq!(hop3.max_chain_expires_at_unix, Some(10_000));
    assert_eq!(hop3.etag.as_deref(), Some("\"hop3\""));
    assert_eq!(
        hop3.last_modified.as_deref(),
        Some("Sun, 06 Nov 1994 08:49:37 GMT")
    );
    assert_eq!(
        hop3.redirect_urls,
        vec![
            "https://example.org/step1",
            "https://example.org/step2",
            "https://example.org/step3"
        ]
    );

    // Invalid directives on hop 1 latch InvalidCacheControl and any_no_store even behind a clean hop 2.
    let mut bad_dir_hop1 = HttpCacheEvidence::hop_accumulator(true);
    bad_dir_hop1.capture_header_at("Cache-Control", "max-age=10, max-age=20", 20_000);
    let mut clean_hop2 = HttpCacheEvidence::hop_accumulator(true);
    clean_hop2.capture_header_at("Cache-Control", "public, max-age=300", 20_002);
    clean_hop2.merge_hop_at(&bad_dir_hop1, 20_000);
    assert_eq!(
        classify_hop_evidence_refusal(&clean_hop2),
        Some(PublicCaptureRefusal::InvalidCacheControl)
    );
    assert!(clean_hop2.has_no_store_any_hop());

    // Clipped oversized header fails completeness closed across the chain.
    let mut clipped_hop1 = HttpCacheEvidence::hop_accumulator(true);
    clipped_hop1.capture_header_at("Cache-Control", &"x".repeat(600), 20_000);
    let mut after_clipped = HttpCacheEvidence::hop_accumulator(true);
    after_clipped.capture_header_at("Cache-Control", "public, max-age=300", 20_005);
    after_clipped.merge_hop_at(&clipped_hop1, 20_000);
    assert!(!after_clipped.cache_evidence_complete);
    assert_eq!(
        classify_hop_evidence_refusal(&after_clipped),
        Some(PublicCaptureRefusal::IncompleteHeaders)
    );

    // Missing Date with Expires uses the hop's explicit receipt timestamp.
    let t_base = parse_http_date_unix("Sun, 06 Nov 1994 08:49:00 GMT").unwrap();
    let mut missing_date_hop = HttpCacheEvidence::hop_accumulator(true);
    missing_date_hop.capture_header_at("Expires", "Sun, 06 Nov 1994 08:50:30 GMT", t_base);
    assert_eq!(
        explicit_hop_deadline_unix(&missing_date_hop, t_base),
        Some(t_base + 90)
    );

    // 2. Verify all three custody owners remain independent over identical HttpCacheEvidence.
    let mut no_cache_no_validator = HttpCacheEvidence::hop_accumulator(true);
    no_cache_no_validator.capture_header_at("Cache-Control", "no-cache", 30_000);
    assert_eq!(classify_single_hop_refusal(&no_cache_no_validator), None);
    assert_eq!(
        evaluate_admission_expiry(
            &no_cache_no_validator,
            200,
            ContentOutcome::Complete,
            128,
            None,
            None,
            30_000
        ),
        None
    );
    assert!(!no_cache_no_validator.has_no_store_any_hop());

    let mut private_cookie = HttpCacheEvidence::hop_accumulator(true);
    private_cookie.capture_header_at("Set-Cookie", "pref=dark", 30_000);
    private_cookie.capture_header_at("Cache-Control", "private, max-age=60", 30_000);
    assert_eq!(
        classify_hop_evidence_refusal(&private_cookie),
        Some(PublicCaptureRefusal::SetCookie)
    );
    assert_eq!(
        evaluate_admission_expiry(
            &private_cookie,
            200,
            ContentOutcome::Complete,
            128,
            Some("\"v1\""),
            None,
            30_000
        ),
        None
    );
    assert!(!private_cookie.has_no_store_any_hop());

    let dir = TempStateDir::new();
    let cache = PageCache::new(dir.path().to_path_buf());
    let url = url::Url::parse("https://example.org/final-304").unwrap();
    let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
    let mut initial = HttpCacheEvidence::hop_accumulator(true);
    initial.capture_header_at("Cache-Control", "public, max-age=10", 40_000);
    initial.capture_header_at("ETag", "\"v1\"", 40_000);
    assert!(cache
        .store(
            cache.current_generation().unwrap(),
            None,
            &key,
            &html_input(url.as_str(), b"<html>v1</html>"),
            &initial,
            40_000
        )
        .unwrap());
    let (PageCacheLookup::Stale(stale), generation) =
        cache.lookup_with_generation(&key, 40_020).unwrap()
    else {
        panic!("expected stale entry with ETag");
    };
    let mut final_304 = HttpCacheEvidence::hop_accumulator(true);
    final_304.capture_header_at("Cache-Control", "no-store", 40_020);
    assert!(matches!(
        cache
            .refresh_on_304_with_admission(generation, &key, stale, &final_304, 40_020, true)
            .unwrap(),
        pleb::policy::page_cache::Refresh304Outcome::Unusable
    ));
    assert!(matches!(cache.lookup(&key, 40_020), PageCacheLookup::Miss));
}

#[tokio::test(flavor = "current_thread")]
async fn page_cache_async_offloading_does_not_stall_tokio_and_shared_locks_allow_concurrent_readers(
) {
    use pleb::fs_private::{acquire_private_lock, acquire_private_lock_shared};
    use pleb::policy::page_cache::{now_unix_secs, PageCache, PageCacheKey};
    use pleb::policy::PageCacheLookup;

    let dir = TempStateDir::new();
    let cache = PageCache::new(dir.path().to_path_buf());
    let url = url::Url::parse("https://example.org/concurrent").unwrap();
    let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
    let now = now_unix_secs();
    let mut ev = HttpCacheEvidence::hop_accumulator(true);
    ev.capture_header_at("Cache-Control", "public, max-age=300", now);
    ev.capture_header_at("ETag", "\"c1\"", now);

    assert!(cache
        .store(
            cache.current_generation().unwrap(),
            None,
            &key,
            &html_input(
                url.as_str(),
                b"<html><body><main><p>Concurrent cache body</p></main></body></html>"
            ),
            &ev,
            now,
        )
        .unwrap());

    let lock_path = dir.join("page-cache.lock");
    let exclusive_lock = acquire_private_lock(&lock_path).unwrap();

    let (cache_r, key_r) = (cache.clone(), key.clone());
    let blocked_lookup = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || cache_r.lookup(&key_r, now + 1))
            .await
            .unwrap()
    });

    let cache_w = cache.clone();
    let url2 = url::Url::parse("https://example.org/concurrent-2").unwrap();
    let key2 = PageCacheKey::build(&url2, AcceptClass::Html).key_hex();
    let (ev_w, key2_w, gen_w) = (
        ev.clone(),
        key2.clone(),
        cache.current_generation().unwrap(),
    );
    let blocked_store = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            cache_w.store(
                gen_w,
                None,
                &key2_w,
                &html_input(url2.as_str(), b"<html>second</html>"),
                &ev_w,
                now,
            )
        })
        .await
        .unwrap()
    });

    let ticks = Arc::new(AtomicUsize::new(0));
    let ticks_c = Arc::clone(&ticks);
    let concurrent_task = tokio::spawn(async move {
        for _ in 0..10 {
            ticks_c.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    tokio::time::timeout(Duration::from_secs(5), concurrent_task)
        .await
        .expect("concurrent Tokio task must not stall while page_cache lock is contended")
        .unwrap();
    assert_eq!(ticks.load(Ordering::SeqCst), 10);
    assert!(
        !blocked_lookup.is_finished(),
        "lookup_async must remain parked until exclusive lock releases"
    );
    assert!(
        !blocked_store.is_finished(),
        "store_async must remain parked until exclusive lock releases"
    );

    drop(exclusive_lock);
    let lookup_res = tokio::time::timeout(Duration::from_secs(5), blocked_lookup)
        .await
        .expect("lookup_async must finish once exclusive lock releases")
        .unwrap();
    assert!(matches!(lookup_res, PageCacheLookup::Fresh(_)));
    let store_res = tokio::time::timeout(Duration::from_secs(5), blocked_store)
        .await
        .expect("store_async must finish once exclusive lock releases")
        .unwrap()
        .unwrap();
    assert!(store_res);

    let server = MockHttpServer::spawn(|_| {
        html_utf8_cc(
            "public, max-age=300",
            &[],
            "<html><head><title>Shared Reader</title></head><body><main><p>Cached under shared read lock.</p></main></body></html>",
        )
    })
    .await;

    let ctx = cache_ctx(&dir);
    let fetch_url = server.url("/shared-read");
    let opts = FetchOptions {
        respect_robots: false,
        ..cronet_opts()
    };
    let seeded = fetch_document(&ctx, &fetch_url, &opts).await.unwrap();
    assert!(!seeded.cached);
    assert_eq!(server.hit_count(), 1);

    let shared_lock = acquire_private_lock_shared(&lock_path).unwrap();
    let reader_handles: Vec<_> = (0..8)
        .map(|_| {
            let (cache, key) = (cache.clone(), key.clone());
            tokio::spawn(async move {
                tokio::task::spawn_blocking(move || {
                    cache.lookup_with_generation(&key, now + 1).unwrap()
                })
                .await
                .unwrap()
            })
        })
        .collect();
    let cached_fetch = tokio::time::timeout(
        Duration::from_secs(5),
        fetch_document(&ctx, &fetch_url, &opts),
    )
    .await
    .expect("cached fetch_document must not block on another shared reader")
    .unwrap();
    assert!(cached_fetch.cached);
    assert_eq!(server.hit_count(), 1);

    for handle in reader_handles {
        let (lookup, _) = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("concurrent shared-lock reader must not block")
            .unwrap();
        assert!(matches!(lookup, PageCacheLookup::Fresh(_)));
    }

    let cache_w2 = cache.clone();
    let url3 = url::Url::parse("https://example.org/concurrent-3").unwrap();
    let key3 = PageCacheKey::build(&url3, AcceptClass::Html).key_hex();
    let (ev_w2, gen_w2) = (ev.clone(), cache.current_generation().unwrap());
    let waiting_writer = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            cache_w2.store(
                gen_w2,
                None,
                &key3,
                &html_input(url3.as_str(), b"<html>third</html>"),
                &ev_w2,
                now,
            )
        })
        .await
        .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !waiting_writer.is_finished(),
        "exclusive writer must wait while shared reader lock is held"
    );

    drop(shared_lock);
    assert!(tokio::time::timeout(Duration::from_secs(5), waiting_writer)
        .await
        .expect("writer must complete once shared reader lock releases")
        .unwrap()
        .unwrap());

    // 3. Concurrent async readers hitting a corrupt entry upgrade safely without deadlock.
    let record_path = dir.join("page-cache").join(format!("{key2}.plebcache"));
    let mut bytes = std::fs::read(&record_path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x55;
    std::fs::write(&record_path, &bytes).unwrap();

    let corrupt_handles: Vec<_> = (0..4)
        .map(|_| {
            let (cache, key2) = (cache.clone(), key2.clone());
            tokio::spawn(async move {
                tokio::task::spawn_blocking(move || cache.lookup(&key2, now + 1))
                    .await
                    .unwrap()
            })
        })
        .collect();
    for handle in corrupt_handles {
        let res = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("concurrent corrupt-entry lookup must not deadlock")
            .unwrap();
        assert!(matches!(res, PageCacheLookup::Miss));
    }
    assert!(
        !record_path.exists(),
        "corrupt entry must be unlinked after shared->exclusive upgrade"
    );
}
