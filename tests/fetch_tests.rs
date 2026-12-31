mod common;

#[cfg(unix)]
use common::write_mock_cef_renderer;
use common::{
    http_html, http_redirect, http_response, test_context, test_runtime_config,
    unused_loopback_addr, MockCdpServer, MockHttpResponse, MockHttpServer, PlebCmd, TempStateDir,
};
use flate2::write::GzEncoder;
use flate2::Compression;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::crawl::{crawl, map, CrawlOptions, DocumentLeafKind, MapOptions, TraversalStopReason};
use pleb::extract::{ExtractOptions, ExtractionScope, OutputFormat, RevealPolicy};
use pleb::fetch::{
    batch_exit_code, fetch_batch, fetch_document, fetch_raw, fetch_staged_asset, parse_batch_stdin,
    sha256_hex, BatchFetchOptions, BatchItemResult, ContentOutcome, FetchError, FetchOptions,
};
use pleb::policy::{
    parse_markdown_link_header, resolve_raw_source_candidate, RawSourceKind, RenderMode,
    ResourcePolicy, SiteCache, SourceMode,
};
use pleb::transport::ProxyPolicy;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn resp(status: &str, ct: &str, body: &[u8]) -> Vec<u8> {
    http_response(status, ct, &[], body)
}

fn cronet_opts() -> FetchOptions {
    FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    }
}

fn crawl_opts(max_depth: u32, max_pages: u32) -> CrawlOptions {
    CrawlOptions {
        max_depth,
        max_pages,
        format: OutputFormat::Markdown,
        scope: ExtractionScope::Clean,
        respect_robots: false,
        path_filter: None,
        ..Default::default()
    }
}

fn html_page(title: &str, body: &str) -> Vec<u8> {
    http_html(format!(
        "<html><head><title>{title}</title></head><body><main>{body}</main></body></html>"
    ))
}

async fn spawn_mock_server() -> MockHttpServer {
    MockHttpServer::spawn(|req| match req.path.as_str() {
        "/inventory/index" => http_html(include_bytes!("corpus/frontier_map_inventory.html")),
        "/inventory/sitemap.xml" => {
            let urls = ["A", "B", "C"]
                .map(|p| format!("<url><loc>{}/ref/{p}</loc></url>", req.base_url))
                .join("");
            resp("200 OK", "application/xml", format!("<urlset>{urls}</urlset>").as_bytes())
        }
        "/page" => http_html(
            "<html><head><title>Mock Page</title></head><body><nav>NavLinks</nav><main><h1>Hello</h1><p>Main body content.</p></main></body></html>",
        ),
        "/docs/sub/entry" => html_page("Nested", r#"<a href="guide?utm_source=x&amp;v=1">Guide</a>"#),
        "/redirect" => http_redirect("302 Found", "/docs/sub/entry"),
        "/data.json" => resp("200 OK", "application/json", br#"{"ok":true,"count":42}"#),
        "/doc.pdf" => resp("200 OK", "application/pdf", b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n"),
        "/logo.svg" => resp("200 OK", "image/svg+xml", br#"<svg xmlns="http://www.w3.org/2000/svg"></svg>"#),
        "/latin1" => resp(
            "200 OK",
            "text/html; charset=iso-8859-1",
            b"<html><body><p>Caf\xe9 menu</p></body></html>",
        ),
        "/missing.png" => resp("404 Not Found", "image/png", b"\x89PNG\r\n\x1a\n"),
        "/blocked" => resp("403 Forbidden", "text/html", b"Access denied"),
        "/missing" => resp("404 Not Found", "text/plain", b"Not found"),
        "/robots.txt" => resp("200 OK", "text/plain", b"User-agent: *\nDisallow: /private\n"),
        "/private" => resp("200 OK", "text/html", b"<html><body><p>Private content</p></body></html>"),
        "/binary" => resp("200 OK", "application/octet-stream", &[0x00, 0xFF, 0xFE, 0x41, 0x42]),
        _ => resp("404 Not Found", "text/plain", b"unknown"),
    })
    .await
}

#[tokio::test]
async fn localhost_google_challenge_precedes_meta_refresh() {
    // A loopback HTTP proxy preserves the Google host without external DNS.
    let requests = Arc::new(AtomicUsize::new(0));
    let targets = Arc::new(AtomicUsize::new(0));
    let (hits, follows) = (Arc::clone(&requests), Arc::clone(&targets));
    let proxy = MockHttpServer::spawn(move |req| {
        let body = if req.path.contains("/sorry/index") {
            hits.fetch_add(1, Ordering::SeqCst);
            r#"<html><head><meta http-equiv="refresh" content="0; url=/destination"></head><body>unusual traffic</body></html>"#
        } else {
            follows.fetch_add(1, Ordering::SeqCst);
            "destination"
        };
        resp("200 OK", "text/html", body.as_bytes())
    })
    .await;
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        proxy: ProxyPolicy::Explicit(proxy.base_url().to_string()),
        ..test_runtime_config(state.path())
    })
    .unwrap();
    let err = fetch_document(
        &ctx,
        "http://www.google.com/sorry/index",
        &FetchOptions {
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, FetchError::Challenge { status: 200, .. }),
        "{err}"
    );
    assert_eq!(
        err.block_reason(),
        Some(pleb::policy::BlockReason::BotChallenge)
    );
    assert_eq!(err.exit_code(), 2);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(targets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fetch_pipeline_end_to_end_against_local_server() {
    let server = spawn_mock_server().await;
    let base = server.base_url();
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);
    let opts = cronet_opts();

    // 1. HTML fetch strips nav and keeps main content.
    let page = fetch_document(&ctx, &format!("{base}/page"), &opts)
        .await
        .unwrap();
    assert_eq!(page.status_code, 200);
    assert_eq!(page.title.as_deref(), Some("Mock Page"));
    assert!(page.content.contains("Main body content."));
    assert!(!page.content.contains("NavLinks"));

    // 2. Redirect captures final_url and resolves relative links against post-redirect path.
    let redir = fetch_document(&ctx, &format!("{base}/redirect"), &opts)
        .await
        .unwrap();
    assert!(redir.final_url.ends_with("/docs/sub/entry"));
    assert!(redir
        .content
        .contains(&format!("[Guide]({base}/docs/sub/guide?v=1)")));

    // 3. JSON projects into structured Markdown.
    let json_doc = fetch_document(&ctx, &format!("{base}/data.json"), &opts)
        .await
        .unwrap();
    assert!(json_doc.content.contains("## Summary"));
    assert!(json_doc.content.contains("| count | 42 |"));
    assert!(json_doc.content.contains("| ok | true |"));
    assert!(json_doc.title.is_none());

    // 4. 403 returns FetchError::Blocked with exit code 2.
    let err_403 = fetch_document(&ctx, &format!("{base}/blocked"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(err_403, FetchError::Blocked { status: 403, .. }));
    assert_eq!(err_403.exit_code(), 2);

    // 5. 404 returns FetchError::HttpError with exit code 3.
    let err_404 = fetch_document(&ctx, &format!("{base}/missing"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(err_404, FetchError::HttpError { status: 404, .. }));
    assert_eq!(err_404.exit_code(), 3);

    // 6. robots.txt is skipped by default and enforced when respect_robots=true.
    let allowed = fetch_document(&ctx, &format!("{base}/private"), &opts)
        .await
        .unwrap();
    assert!(allowed.content.contains("Private content"));
    let robots_opts = FetchOptions {
        respect_robots: true,
        extract: ExtractOptions {
            format: OutputFormat::Markdown,
            ..Default::default()
        },
        ..opts.clone()
    };
    let err_robots = fetch_document(&ctx, &format!("{base}/private"), &robots_opts)
        .await
        .unwrap_err();
    assert!(matches!(err_robots, FetchError::RobotsDisallowed { .. }));
    assert_eq!(err_robots.exit_code(), 2);

    // 7. Raw fetch preserves arbitrary binary bytes cleanly.
    let raw = fetch_raw(&ctx, &format!("{base}/binary"), false)
        .await
        .unwrap();
    assert_eq!(raw.bytes, vec![0x00, 0xFF, 0xFE, 0x41, 0x42]);

    // 8. Binary guard rejects PDF and NUL octet-stream with exit code 5,
    // allows SVG passthrough and Latin-1 HTML, and keeps 404 PNG as HttpError (exit 3).
    let err_pdf = fetch_document(&ctx, &format!("{base}/doc.pdf"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(err_pdf, FetchError::UnsupportedContentType { .. }));
    assert_eq!(err_pdf.exit_code(), 5);
    assert_eq!(
        fetch_document(&ctx, &format!("{base}/binary"), &opts)
            .await
            .unwrap_err()
            .exit_code(),
        5
    );

    let svg = fetch_document(&ctx, &format!("{base}/logo.svg"), &opts)
        .await
        .unwrap();
    assert!(svg
        .content
        .contains("[SVG graphic: no embedded text labels"));

    let latin1 = fetch_document(&ctx, &format!("{base}/latin1"), &opts)
        .await
        .unwrap();
    assert!(latin1.content.contains("Caf"));

    let err_404_png = fetch_document(&ctx, &format!("{base}/missing.png"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(
        err_404_png,
        FetchError::HttpError { status: 404, .. }
    ));
    assert_eq!(err_404_png.exit_code(), 3);
}

#[tokio::test]
async fn fetch_concurrent_requests_and_clean_teardown() {
    let server = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);
    let opts = cronet_opts();

    let (u1, u2, u3, u4) = (
        server.url("/page"),
        server.url("/data.json"),
        server.url("/redirect"),
        server.url("/logo.svg"),
    );
    let (r1, r2, r3, r4) = tokio::join!(
        fetch_document(&ctx, &u1, &opts),
        fetch_document(&ctx, &u2, &opts),
        fetch_document(&ctx, &u3, &opts),
        fetch_document(&ctx, &u4, &opts),
    );
    assert_eq!(r1.unwrap().status_code, 200);
    let r2_doc = r2.unwrap();
    assert!(r2_doc.content.contains("| count | 42 |"));
    assert!(r2_doc.content.contains("| ok | true |"));
    assert!(r3.unwrap().final_url.ends_with("/docs/sub/entry"));
    assert!(r4
        .unwrap()
        .content
        .contains("[SVG graphic: no embedded text labels"));
}

#[tokio::test]
async fn fetch_enforces_max_response_bytes() {
    let server = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        max_response_bytes: Some(16),
        ..test_runtime_config(state_dir.path())
    })
    .unwrap();

    let err_doc = fetch_document(&ctx, &server.url("/page"), &cronet_opts())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err_doc,
            FetchError::ResponseTooLarge {
                limit_bytes: 16,
                ..
            }
        ),
        "unexpected document error: {err_doc:?}"
    );
    assert_eq!(err_doc.exit_code(), 8);
    assert_eq!(err_doc.kind(), "response_too_large");

    let err_raw = fetch_raw(&ctx, &server.url("/page"), false)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err_raw,
            FetchError::ResponseTooLarge {
                limit_bytes: 16,
                ..
            }
        ),
        "unexpected raw error: {err_raw:?}"
    );
}

#[tokio::test]
async fn fetch_batch_enforces_concurrency_and_exit_codes() {
    assert_eq!(
        parse_batch_stdin("\n# comment\n  https://a.example  \n\nhttps://b.example\n"),
        vec![
            "https://a.example".to_string(),
            "https://b.example".to_string()
        ]
    );

    let server = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = Arc::new(test_context(&state_dir));
    let batch_opts = BatchFetchOptions {
        fetch: cronet_opts(),
        concurrency: 4,
        metadata_only: true,
    };

    let mut streamed = 0usize;
    let mut mixed = fetch_batch(
        ctx.clone(),
        vec![
            server.url("/page"),
            server.url("/missing"),
            server.url("/data.json"),
        ],
        batch_opts.clone(),
        |_, item| {
            streamed += 1;
            if let BatchItemResult::Success(s) = item {
                assert!(s.content.is_none());
            }
        },
    )
    .await;
    assert_eq!(streamed, 3);
    mixed.sort_by_key(|(idx, _)| *idx);
    let mixed_items: Vec<_> = mixed.into_iter().map(|(_, item)| item).collect();
    assert_eq!(batch_exit_code(&mixed_items), 4);

    let all_404 = fetch_batch(
        ctx.clone(),
        vec![server.url("/missing"), server.url("/missing2")],
        batch_opts.clone(),
        |_, _| {},
    )
    .await;
    assert_eq!(
        batch_exit_code(&all_404.into_iter().map(|(_, i)| i).collect::<Vec<_>>()),
        3
    );

    let hetero = fetch_batch(
        ctx.clone(),
        vec![server.url("/blocked"), server.url("/missing")],
        batch_opts,
        |_, _| {},
    )
    .await;
    assert_eq!(
        batch_exit_code(&hetero.into_iter().map(|(_, i)| i).collect::<Vec<_>>()),
        1
    );
}

#[tokio::test]
async fn crawl_updates_origin_after_seed_redirect() {
    let target = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/home" => html_page(
            "Home",
            &format!(
                r#"<a href="{}/home">Self</a><a href="/child">Child</a>"#,
                req.base_url
            ),
        ),
        "/child" => html_page("Child", "<p>Child body</p>"),
        _ => resp("404 Not Found", "text/plain", b"missing"),
    })
    .await;
    let redirect_target = target.url("/home");
    let seed =
        MockHttpServer::spawn(move |_| http_redirect("301 Moved Permanently", &redirect_target))
            .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    let res = crawl(&ctx, &seed.url("/start"), crawl_opts(1, 5))
        .await
        .unwrap();
    assert_eq!(res.seed_final_origin.as_deref(), Some(target.base_url()));
    let urls: Vec<&str> = res.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(urls, vec![target.url("/home"), target.url("/child")]);
}

#[tokio::test]
async fn crawl_enforces_max_pages_and_deterministic_order_under_concurrency() {
    let server = MockHttpServer::spawn(|req| {
        // Stagger delays so /p1 finishes AFTER /p2 and /p3 to test deterministic sorting.
        let delay_ms = match req.path.as_str() {
            "/p1" => 180,
            "/p2" => 60,
            "/p3" => 10,
            _ => 0,
        };
        let r = match req.path.as_str() {
            "/" => html_page(
                "Seed",
                r#"<a href="/p1">P1</a><a href="/p2">P2</a><a href="/p3">P3</a><a href="/p4">P4</a><a href="/p5">P5</a>"#,
            ),
            p @ ("/p1" | "/p2" | "/p3" | "/p4" | "/p5") => html_page(p, &format!("<p>Body {p}</p>")),
            _ => resp("404 Not Found", "text/plain", b"missing"),
        };
        MockHttpResponse::raw(r).delay(Duration::from_millis(delay_ms))
    })
    .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    let res = crawl(&ctx, &server.url("/"), crawl_opts(1, 4))
        .await
        .unwrap();
    assert_eq!(res.pages.len(), 4);
    let urls: Vec<&str> = res.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            server.url("/"),
            server.url("/p1"),
            server.url("/p2"),
            server.url("/p3")
        ]
    );
}

#[tokio::test]
async fn crawl_propagates_seed_error_and_skips_broken_child_links() {
    let server = MockHttpServer::builder()
        .route(
            "/seed-ok",
            html_page(
                "Seed OK",
                r#"<a href="/broken-child">Broken</a><a href="/good-child">Good</a>"#,
            ),
        )
        .route(
            "/good-child",
            html_page("Good Child", "<p>Recovered child.</p>"),
        )
        .start()
        .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);
    let opts = crawl_opts(1, 5);

    let seed_err = crawl(&ctx, &server.url("/missing-seed"), opts.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        seed_err.downcast_ref::<FetchError>(),
        Some(FetchError::HttpError { status: 404, .. })
    ));

    let res = crawl(&ctx, &server.url("/seed-ok"), opts).await.unwrap();
    let urls: Vec<&str> = res.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![server.url("/seed-ok"), server.url("/good-child")]
    );
}

#[tokio::test]
async fn robots_cache_coalesces_concurrent_cold_requests() {
    let robots_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&robots_hits);
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let body = format!(
                "User-agent: *\nDisallow: /secret\nSitemap: {}/custom-map.xml\n",
                req.base_url
            );
            MockHttpResponse::text("200 OK", body).delay(Duration::from_millis(120))
        }
        "/custom-map.xml" => {
            let body = format!(
                r#"<urlset><url><loc>{}/from-custom-map</loc></url></urlset>"#,
                req.base_url
            );
            MockHttpResponse::ok("application/xml", body)
        }
        _ => MockHttpResponse::text("404 Not Found", "missing"),
    })
    .await;
    let state_dir = TempStateDir::new();
    let ctx = Arc::new(test_context(&state_dir));

    let mut handles = Vec::new();
    for i in 0..8 {
        let ctx_clone = Arc::clone(&ctx);
        let url = if i % 2 == 0 {
            server.url(&format!("/public/{i}"))
        } else {
            server.url(&format!("/secret/{i}"))
        };
        handles.push(tokio::spawn(async move {
            let client = ctx_clone.client().unwrap();
            ctx_clone.robots.is_allowed(&client, &url).await
        }));
    }
    for (i, handle) in handles.into_iter().enumerate() {
        assert_eq!(handle.await.unwrap(), i % 2 == 0);
    }

    let mapped = map(
        &ctx,
        &server.url("/"),
        MapOptions {
            limit: 10,
            use_sitemap: true,
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        mapped.urls.iter().any(|u| u.ends_with("/from-custom-map")),
        "expected /from-custom-map from custom robots Sitemap directive, got {:?}",
        mapped.urls
    );
    assert_eq!(
        robots_hits.load(Ordering::SeqCst),
        1,
        "concurrent cold requests must coalesce into a single /robots.txt fetch"
    );
}

#[tokio::test]
async fn map_resolves_recursive_sitemapindex_guards_and_gzip_sitemaps() {
    let server = MockHttpServer::spawn(|req| {
        let origin = &req.base_url;
        match req.path.as_str() {
            "/robots.txt" => resp(
                "200 OK",
                "text/plain",
                format!("User-agent: *\nDisallow: /blocked-by-robots\nSitemap: {origin}/gz-sitemap.xml.gz\n").as_bytes(),
            ),
            // Depth 0: namespaced sitemapindex with a cycle back to itself + depth chain.
            "/sitemap.xml" => resp(
                "200 OK",
                "application/xml",
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                    <sm:sitemapindex xmlns:sm="http://www.sitemaps.org/schemas/sitemap/0.9">
                      <sm:sitemap><sm:loc>{origin}/index-d1.xml</sm:loc></sm:sitemap>
                      <sm:sitemap><sm:loc>{origin}/sitemap.xml</sm:loc></sm:sitemap>
                    </sm:sitemapindex>"#
                )
                .as_bytes(),
            ),
            // Depth 1: points back to /sitemap.xml (cycle) and forward to depth 2 + leaf urlset.
            "/index-d1.xml" => resp(
                "200 OK",
                "application/xml",
                format!(
                    r#"<sitemapindex>
                      <sitemap><loc>{origin}/sitemap.xml</loc></sitemap>
                      <sitemap><loc>{origin}/leaf-d2.xml</loc></sitemap>
                      <sitemap><loc>{origin}/index-d2.xml</loc></sitemap>
                    </sitemapindex>"#
                )
                .as_bytes(),
            ),
            // Depth 2 leaf: CDATA, &amp; entity, cross-origin URL, robots-disallowed URL.
            "/leaf-d2.xml" => resp(
                "200 OK",
                "application/xml",
                format!(
                    r#"<sm:urlset xmlns:sm="http://www.sitemaps.org/schemas/sitemap/0.9">
                      <sm:url><sm:loc><![CDATA[{origin}/from-cdata?a=1&b=2]]></sm:loc></sm:url>
                      <sm:url><sm:loc>{origin}/from-entity?x=1&amp;y=2</sm:loc></sm:url>
                      <sm:url><sm:loc>{origin}/blocked-by-robots</sm:loc></sm:url>
                      <sm:url><sm:loc>https://other.example.com/offsite</sm:loc></sm:url>
                    </sm:urlset>"#
                )
                .as_bytes(),
            ),
            // Depth 2 -> Depth 3 -> Depth 4 (depth 4 must NOT be fetched because depth <= 3).
            "/index-d2.xml" => resp(
                "200 OK",
                "application/xml",
                format!(r#"<sitemapindex><sitemap><loc>{origin}/index-d3.xml</loc></sitemap></sitemapindex>"#).as_bytes(),
            ),
            "/index-d3.xml" => resp(
                "200 OK",
                "application/xml",
                format!(r#"<sitemapindex><sitemap><loc>{origin}/too-deep-d4.xml</loc></sitemap></sitemapindex>"#).as_bytes(),
            ),
            "/too-deep-d4.xml" => resp(
                "200 OK",
                "application/xml",
                format!(r#"<urlset><url><loc>{origin}/too-deep-page</loc></url></urlset>"#).as_bytes(),
            ),
            // Raw gzip-compressed sitemap discovered from robots.txt Sitemap: directive.
            "/gz-sitemap.xml.gz" => {
                let xml = format!(r#"<urlset><url><loc>{origin}/from-gzip</loc></url></urlset>"#);
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(xml.as_bytes()).unwrap();
                resp("200 OK", "application/gzip", &encoder.finish().unwrap())
            }
            "/" => http_html("<html><body><main><p>Home</p></main></body></html>"),
            _ => resp("404 Not Found", "text/plain", b"missing"),
        }
    })
    .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    let res = map(
        &ctx,
        &server.url("/"),
        MapOptions {
            limit: 50,
            use_sitemap: true,
            respect_robots: true,
            path_filter: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(res.urls.contains(&server.url("/from-gzip")));
    assert!(res.urls.contains(&server.url("/from-cdata?a=1&b=2")));
    assert!(res.urls.contains(&server.url("/from-entity?x=1&y=2")));
    assert!(!res.urls.iter().any(|u| u.contains("blocked-by-robots")));
    assert!(!res.urls.iter().any(|u| u.contains("other.example.com")));
    assert!(!res.urls.iter().any(|u| u.contains("too-deep-page")));
    assert_eq!(res.from_sitemap, 3);
}

#[tokio::test]
async fn adversarial_corrupt_gzip_sitemap_is_skipped_without_breaking_valid_sitemap() {
    let server = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/robots.txt" => resp(
            "200 OK",
            "text/plain",
            format!("User-agent: *\nSitemap: {}/corrupt.xml.gz\n", req.base_url).as_bytes(),
        ),
        // Valid gzip magic bytes followed by corrupted deflate stream.
        "/corrupt.xml.gz" => resp(
            "200 OK",
            "application/gzip",
            b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xffCORRUPT_DEFLATE_PAYLOAD",
        ),
        "/sitemap.xml" => resp(
            "200 OK",
            "application/xml",
            format!(
                r#"<urlset><url><loc>{}/survived-corrupt-gz</loc></url></urlset>"#,
                req.base_url
            )
            .as_bytes(),
        ),
        "/" => http_html("<html><body><main><p>Home</p></main></body></html>"),
        _ => resp("404 Not Found", "text/plain", b"missing"),
    })
    .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    let res = map(
        &ctx,
        &server.url("/"),
        MapOptions {
            limit: 10,
            use_sitemap: true,
            respect_robots: true,
            path_filter: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(res.urls.contains(&server.url("/survived-corrupt-gz")));
    assert_eq!(res.from_sitemap, 1);
}

#[tokio::test]
async fn adversarial_fetch_document_decodes_windows1252_over_http() {
    let server = MockHttpServer::spawn(|_| {
        let body: &[u8] = b"<!DOCTYPE html><html><head><title>Caf\xe9</title></head><body><main><h1>Caf\xe9</h1><p>Price \x8012 \x97 \x93ok\x94</p></main></body></html>";
        resp("200 OK", "text/html; charset=windows-1252", body)
    })
    .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);
    let out = fetch_document(&ctx, &server.url("/cafe"), &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(out.title.as_deref(), Some("Café"));
    assert!(out.content.contains("Price €12 — “ok”"));
    assert!(!out.content.contains('\u{FFFD}'));
}

#[cfg(unix)]
#[tokio::test]
async fn cef_challenge_interstitial_fails_fast_without_retry() {
    assert_cef_challenge_is_terminal(RenderMode::Cef).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cached_cef_primary_challenge_does_not_fall_back_to_http() {
    assert_cef_challenge_is_terminal(RenderMode::Auto).await;
}

#[cfg(unix)]
const MOCK_CF_CHALLENGE_PY: &str = r#"status = 403
html = b"<html><head><title>Just a moment...</title></head><body><div id='cf-challenge-running'>Checking your browser before accessing</div></body></html>""#;

#[cfg(unix)]
async fn assert_cef_challenge_is_terminal(render: RenderMode) {
    let server = MockHttpServer::spawn(|_| http_html("<main>Network response</main>")).await;
    let url = server.url("/challenge");
    let state_dir = TempStateDir::new();
    let count_file = state_dir.join("invocations.log");
    let renderer_bin = write_mock_cef_renderer(
        state_dir.path(),
        &format!("count_path = {count_file:?}"),
        Some(&format!("with open(count_path, \"a\") as f:\n    f.write(req[\"url\"] + \"\\n\")\n{MOCK_CF_CHALLENGE_PY}")),
    );
    let ctx = RuntimeContext::new(RuntimeConfig {
        timeout: Duration::from_secs(10),
        cef_timeout: Duration::from_secs(10),
        cef_renderer_executable: Some(renderer_bin),
        daemon_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        ..test_runtime_config(state_dir.path())
    })
    .unwrap();

    let key = SiteCache::key(&url::Url::parse(&url).unwrap());
    ctx.site_cache.record(&key, "cef");
    let cached = ctx.site_cache.get(&key).unwrap();
    let plan = pleb::policy::plan_strategy(
        render,
        ctx.rules.get("127.0.0.1"),
        Some(&cached),
        ctx.cef.is_available(),
        false,
        false,
    );
    assert_eq!(plan.primary, pleb::policy::PrimaryTransport::Cef);
    assert_eq!(plan.allow_cronet_fallback, render == RenderMode::Auto);

    let err = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render,
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(server.hit_count(), 0);
    assert!(
        matches!(err, FetchError::Challenge { status: 403, .. }),
        "expected FetchError::Challenge, got {err:?}"
    );
    assert_eq!(err.exit_code(), 2);
    assert_eq!(
        std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count(),
        1,
        "CEF must fail fast on challenge interstitial without retrying"
    );
}

#[cfg(unix)]
fn challenge_renderer_context(state_dir: &TempStateDir) -> RuntimeContext {
    mock_renderer_context(state_dir, false)
}

#[cfg(unix)]
fn mock_renderer_context(state_dir: &TempStateDir, success: bool) -> RuntimeContext {
    let req_py = if success {
        r#"status = 200
html = b"<main><h1>Rendered</h1><p>Complete browser content for this page.</p></main>""#
    } else {
        MOCK_CF_CHALLENGE_PY
    };
    let marker = state_dir.join("spawned");
    let renderer_bin = write_mock_cef_renderer(
        state_dir.path(),
        &format!("open({marker:?}, \"a\").close()"),
        Some(req_py),
    );
    RuntimeContext::new(RuntimeConfig {
        timeout: Duration::from_secs(10),
        cef_timeout: Duration::from_secs(10),
        cef_renderer_executable: Some(renderer_bin),
        ..test_runtime_config(state_dir.path())
    })
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn auto_cef_escalation_preserves_rendered_challenge_classification() {
    let origin = spawn_escalation_origin_server().await;
    for path in ["/js-shell", "/blocked-page"] {
        let state_dir = TempStateDir::new();
        let ctx = challenge_renderer_context(&state_dir);
        let result = fetch_document(&ctx, &origin.url(path), &FetchOptions::default()).await;
        assert!(
            matches!(result, Err(FetchError::Challenge { .. })),
            "{path}: expected FetchError::Challenge, got {:?}",
            result.map(|out| out.warning)
        );
        // Static-first must reach the same renderer for ordinary blocks and
        // incomplete HTML, without replacing an existing browser preference.
        for route in [path, "/unmounted"] {
            let url = origin.url(route);
            let key = SiteCache::key(&url::Url::parse(&url).unwrap());
            ctx.site_cache.record(&key, "cef");
            let options = FetchOptions {
                extract: ExtractOptions {
                    reveal: RevealPolicy::Tabs,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(matches!(
                fetch_document(&ctx, &url, &options).await,
                Err(FetchError::Challenge { .. })
            ));
            assert_eq!(ctx.site_cache.get(&key).unwrap().strategy, "cef");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn offline_auto_reveal_all_keeps_static_and_switch_only_pages_static() {
    use pleb::policy::page_cache::{now_unix_secs, AcceptClass, PageCacheKey, PageCacheStoreInput};
    use pleb::transport::HttpCacheEvidence;
    let state = TempStateDir::new();
    let ctx = challenge_renderer_context(&state);
    let marker = state.join("spawned");
    let seed = |path: &str, body: &[u8]| {
        let url = format!("https://example.org/{path}");
        let key = PageCacheKey::build(&url.parse().unwrap(), AcceptClass::Html).key_hex();
        let cache = &ctx.page_cache;
        assert!(cache
            .store(
                cache.current_generation().unwrap(),
                None,
                &key,
                &PageCacheStoreInput {
                    request_url: url.clone(),
                    final_url: url.clone(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/html".into()),
                    strategy: "cronet".into(),
                    content_outcome: ContentOutcome::Complete,
                    body,
                },
                &HttpCacheEvidence {
                    cache_evidence_complete: true,
                    anonymous_cache_request: true,
                    cache_control: vec!["public, max-age=300".into()],
                    ..Default::default()
                },
                now_unix_secs(),
            )
            .unwrap());
        url
    };
    let opts = FetchOptions {
        render: RenderMode::Auto,
        extract: ExtractOptions {
            reveal: RevealPolicy::All,
            ..Default::default()
        },
        ..Default::default()
    };
    let plain = seed("plain", b"<main><p>Plain HTML</p></main>");
    let pricing = seed(
        "pricing",
        br#"<main><h1>Pricing</h1>
        <button role="switch" aria-checked="false">Annual pricing</button>
        <p>Starter plan</p></main>"#,
    );
    for (url, expected) in [(plain, "Plain HTML"), (pricing, "Starter plan")] {
        let result = fetch_document(&ctx, &url, &opts).await.unwrap();
        assert!(result.cached && result.content.contains(expected));
        assert!(!marker.exists(), "{url}");
    }
    // Positive control: the same static acquisition must escalate a missing panel.
    let url = seed("unmounted", UNMOUNTED_HTML);
    let key = SiteCache::key(&url.parse().unwrap());
    ctx.site_cache.record(&key, "cef");
    let result = fetch_document(&ctx, &url, &opts).await;
    assert!(
        matches!(result, Err(FetchError::Challenge { .. })),
        "{result:?}"
    );
    assert!(marker.exists());
    assert_eq!(ctx.site_cache.get(&key).unwrap().strategy, "cef");
}

#[cfg(unix)]
#[tokio::test]
async fn auto_mode_fails_fast_on_cronet_challenge_without_escalating_to_cef() {
    let server = MockHttpServer::spawn(|_| {
        resp(
            "403 Forbidden",
            "text/html",
            br#"<html><head><title>Just a moment...</title></head><body><script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script></body></html>"#,
        )
    })
    .await;
    let state_dir = TempStateDir::new();
    let count_file = state_dir.join("auto_challenge_cef.log");
    let renderer_bin = write_mock_cef_renderer(
        state_dir.path(),
        &format!("with open({count_file:?}, \"a\") as f:\n    f.write(\"spawned\\n\")"),
        None,
    );
    let ctx = RuntimeContext::new(RuntimeConfig {
        cef_renderer_executable: Some(renderer_bin),
        ..test_runtime_config(state_dir.path())
    })
    .unwrap();

    let err = fetch_document(
        &ctx,
        &server.url("/cf"),
        &FetchOptions {
            render: RenderMode::Auto,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, FetchError::Challenge { status: 403, .. }),
        "expected FetchError::Challenge, got {err:?}"
    );
    assert_eq!(err.exit_code(), 2);
    assert!(
        !count_file.exists(),
        "RenderMode::Auto must fail fast on Cronet challenge without spawning CEF"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn adversarial_cef_transient_empty_render_retries_once_and_succeeds() {
    let state_dir = TempStateDir::new();
    let count_file = state_dir.join("retry_invocations.log");
    let req_py = format!(
        r#"with open({count_file:?}, "a") as f:
    f.write(str(attempt) + "\n")
if attempt == 1:
    # An empty successful response can be retried. A zero-status success is
    # malformed IPC and must terminate the attempt before classification.
    status = 200
    html = b""
else:
    status = 200
    html = b"<html><head><title>Recovered</title></head><body><main><h1>Recovered</h1><p>Second CEF attempt succeeded cleanly.</p></main></body></html>""#
    );
    let renderer_bin = write_mock_cef_renderer(state_dir.path(), "", Some(&req_py));
    let ctx = RuntimeContext::new(RuntimeConfig {
        timeout: Duration::from_secs(10),
        cef_timeout: Duration::from_secs(10),
        cef_renderer_executable: Some(renderer_bin),
        ..test_runtime_config(state_dir.path())
    })
    .unwrap();

    let out = fetch_document(
        &ctx,
        "https://transient.example/page",
        &FetchOptions {
            render: RenderMode::Cef,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(out.status_code, 200);
    assert_eq!(out.title.as_deref(), Some("Recovered"));
    assert!(out
        .content
        .contains("Second CEF attempt succeeded cleanly."));
    assert_eq!(
        std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count(),
        2,
        "non-challenge empty CEF render should still retry once"
    );
}

#[tokio::test]
async fn source_negotiation_dot_md_probe_and_bypass_modes() {
    let server = MockHttpServer::builder()
        .route("/docs/guide", html_page("HTML Guide", "<p>HTML body</p>"))
        .route(
            "/docs/guide.md",
            resp(
                "200 OK",
                "text/markdown; charset=utf-8",
                b"# Markdown Guide\n\nClean markdown mirror from dot-md probe.",
            ),
        )
        .route(
            "/docs/soft404",
            html_page("Real Page", "<p>Real HTML content</p>"),
        )
        .route(
            "/docs/soft404.md",
            http_html("<html><body>Soft 404 HTML page</body></html>"),
        )
        .start()
        .await;

    // Verify public forge raw-source & RFC 8288 Link header resolvers.
    let gh_url =
        url::Url::parse("https://github.com/tokio-rs/tokio/blob/master/tokio/src/lib.rs").unwrap();
    let cand = resolve_raw_source_candidate(&gh_url).unwrap();
    assert_eq!(
        cand.raw_url.as_str(),
        "https://raw.githubusercontent.com/tokio-rs/tokio/master/tokio/src/lib.rs"
    );
    assert_eq!(
        cand.kind,
        RawSourceKind::Code {
            language: Some("rust")
        }
    );
    let link_base = url::Url::parse("https://docs.example.com/guide").unwrap();
    let parsed_link = parse_markdown_link_header(
        r#"</guide.md>; rel="alternate"; type="text/markdown""#,
        &link_base,
    )
    .unwrap();
    assert_eq!(parsed_link.as_str(), "https://docs.example.com/guide.md");

    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    // 1. SourceMode::Negotiate probes <path>.md when HTML lacks an alternate link.
    let negotiate_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Negotiate,
        ..Default::default()
    };
    let res = fetch_document(&ctx, &server.url("/docs/guide"), &negotiate_opts)
        .await
        .unwrap();
    assert_eq!(res.strategy, "markdown_mirror");
    assert!(res.final_url.ends_with("/docs/guide"));
    assert!(res
        .content
        .contains("Clean markdown mirror from dot-md probe."));

    // 2. Soft-404 HTML returned for <path>.md is rejected; original HTML is kept.
    let soft404 = fetch_document(&ctx, &server.url("/docs/soft404"), &negotiate_opts)
        .await
        .unwrap();
    assert_ne!(soft404.strategy, "markdown_mirror");
    assert!(soft404.content.contains("Real HTML content"));

    // 3. SourceMode::Literal bypasses structured source resolution.
    let none_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Literal,
        ..Default::default()
    };
    let none_res = fetch_document(&ctx, &server.url("/docs/guide"), &none_opts)
        .await
        .unwrap();
    assert_ne!(none_res.strategy, "markdown_mirror");
    assert!(none_res.content.contains("HTML body"));

    // 4. OutputFormat::Html bypasses structured source resolution even with SourceMode::Negotiate.
    let html_opts = FetchOptions {
        extract: ExtractOptions {
            format: OutputFormat::Html,
            ..Default::default()
        },
        ..negotiate_opts
    };
    let html_res = fetch_document(&ctx, &server.url("/docs/guide"), &html_opts)
        .await
        .unwrap();
    assert_ne!(html_res.strategy, "markdown_mirror");
    assert!(html_res.content.contains("<p>HTML body</p>"));
}

#[tokio::test]
async fn source_negotiation_follows_http_link_html_alternate_and_accept_markdown() {
    let server = MockHttpServer::spawn(|req| {
        let accepts_md = req.accepts("text/markdown");
        match req.path.as_str() {
            "/pricing" if accepts_md => resp("200 OK", "text/markdown", b"Monthly plans and limits."),
            "/pricing" => resp(
                "200 OK",
                "text/html",
                br#"<title>Pricing guide</title><meta name="author" content="Example Team"><meta property="article:published_time" content="2026-08-01"><link rel="alternate" type="text/markdown" href="/pricing#markdown"><main>Pricing details <a href="/html-only">Compare plans</a></main>"#,
            ),
            "/ignore" if accepts_md => resp("200 OK", "text/markdown", b"<!doctype html><html><body>Incorrect MIME</body></html>"),
            "/plain-alt" => resp(
                "200 OK",
                "text/html",
                br#"<meta name=author content=Inherited><link rel="alternate" type="text/markdown" href="/plain"><main>Fallback</main>"#,
            ),
            "/plain" => resp(
                "200 OK",
                "text/plain",
                b"---\nauthor: Explicit Author\n---\n\nPlans\n<script type='application/ld+json'>{\"name\":\"Hidden\"}</script>",
            ),
            "/ignore" => resp(
                "200 OK",
                "text/html",
                br#"<link rel="alternate" type="text/markdown" href="/ignore"><main>Ordinary pricing page</main>"#,
            ),
            "/link-header" => http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Link", r#"</mirrors/link-header.md>; rel="alternate"; type="text/markdown""#)],
                b"<html><head><title>HTML Chrome</title></head><body><main><p>Heavy HTML page.</p></main></body></html>",
            ),
            "/mirrors/link-header.md" => resp(
                "200 OK",
                "text/markdown; charset=utf-8",
                b"---\ntitle: Link Mirror Title\n---\n\nFrom HTTP Link header with [Sibling](./sibling.md).\n",
            ),
            "/html-alternate" => http_html(
                br#"<html><head><title>HTML Alternate Page</title><meta name=author content=Editor><link rel="alternate" type="text/markdown" href="/mirrors/html-alt.md"></head><body><main><p>HTML fallback body.</p></main></body></html>"#,
            ),
            "/mirrors/html-alt.md" => resp(
                "200 OK",
                "text/markdown; charset=utf-8",
                b"---\ntitle: HTML Alt Mirror\n---\n\nFrom HTML head link alternate.\n",
            ),
            "/binary-mirror" => http_html(
                br#"<html><head><title>Binary Mirror Fallback</title><link rel="alternate" type="text/markdown" href="/mirrors/fake-png.md"></head><body><main><p>Safe HTML fallback.</p></main></body></html>"#,
            ),
            "/mirrors/fake-png.md" => resp(
                "200 OK",
                "text/markdown; charset=utf-8",
                b"\x89PNG\r\n\x1a\n\x00\x00binary-disguised-as-markdown",
            ),
            "/challenged-mirror" => resp(
                "200 OK",
                "text/html",
                b"<html><head><title>Guide</title><link rel='alternate' type='text/markdown' href='/mirrors/challenge.md'></head><body><main><p>Guide fallback.</p></main></body></html>",
            ),
            "/mirrors/challenge.md" => resp(
                "503 Service Unavailable",
                "text/markdown",
                b"<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing... /cdn-cgi/challenge-platform/</body></html>",
            ),
            "/negotiable" if accepts_md => resp(
                "200 OK",
                "text/markdown; charset=utf-8",
                b"# Negotiated Markdown\n\nServed directly via Accept header.\n",
            ),
            "/negotiable" => html_page("Default Chrome HTML", "<p>Standard HTML response.</p>"),
            _ => resp("404 Not Found", "text/plain", b"missing"),
        }
    })
    .await;
    let base = server.base_url();
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);
    let auto_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Auto,
        ..Default::default()
    };

    let plain = fetch_document(&ctx, &server.url("/plain-alt"), &auto_opts)
        .await
        .unwrap();
    assert_eq!(plain.author.as_deref(), Some("Explicit Author"));
    assert!(plain.content.contains("Plans") && !plain.content.contains("Hidden"));
    let fetched =
        pleb::fetch::fetch_document_with_links(&ctx, &server.url("/pricing"), &auto_opts, true)
            .await
            .unwrap();
    assert!(fetched
        .discovered_links_with_titles
        .iter()
        .any(|(url, _, _)| url.path() == "/html-only"));
    let pricing = fetched.output;
    assert_eq!(pricing.strategy, "markdown_negotiated");
    assert_eq!(pricing.title.as_deref(), Some("Pricing guide"));
    assert_eq!(pricing.author.as_deref(), Some("Example Team"));
    assert_eq!(pricing.published_date.as_deref(), Some("2026-08-01"));
    assert!(pricing.content.contains("Monthly plans"));
    let ignored = fetch_document(&ctx, &server.url("/ignore"), &auto_opts)
        .await
        .unwrap();
    assert!(ignored.content.contains("Ordinary pricing page"));
    assert_ne!(ignored.strategy, "markdown_negotiated");

    // 1. HTTP Link header Markdown mirror follow in SourceMode::Auto.
    let link_res = fetch_document(&ctx, &server.url("/link-header"), &auto_opts)
        .await
        .unwrap();
    assert_eq!(link_res.strategy, "markdown_mirror");
    assert!(link_res.final_url.ends_with("/link-header"));
    assert_eq!(link_res.title.as_deref(), Some("Link Mirror Title"));
    assert!(link_res.content.contains("From HTTP Link header"));
    assert!(
        link_res
            .content
            .contains(&format!("[Sibling]({base}/mirrors/sibling.md)")),
        "relative link in mirror should resolve against mirror URL, got: {}",
        link_res.content
    );
    assert!(!link_res.content.contains("Heavy HTML page."));

    // 2. HTML <link rel="alternate" type="text/markdown"> mirror follow in SourceMode::Auto.
    let alt_res = fetch_document(&ctx, &server.url("/html-alternate"), &auto_opts)
        .await
        .unwrap();
    assert_eq!(alt_res.strategy, "markdown_mirror");
    assert_eq!(alt_res.author.as_deref(), Some("Editor"));
    assert!(alt_res.final_url.ends_with("/html-alternate"));
    assert_eq!(alt_res.title.as_deref(), Some("HTML Alt Mirror"));
    assert!(alt_res.content.contains("From HTML head link alternate."));
    assert!(!alt_res.content.contains("HTML fallback body."));

    // 3. SourceMode::Auto preserves default Chrome Accept header (does NOT negotiate Markdown).
    let auto_neg = fetch_document(&ctx, &server.url("/negotiable"), &auto_opts)
        .await
        .unwrap();
    assert_ne!(auto_neg.strategy, "markdown_negotiated");
    assert!(auto_neg.content.contains("Standard HTML response."));

    // 4. SourceMode::Negotiate sends Accept: text/markdown and returns strategy == "markdown_negotiated".
    let neg_res = fetch_document(
        &ctx,
        &server.url("/negotiable"),
        &FetchOptions {
            render: RenderMode::Cronet,
            source: SourceMode::Negotiate,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(neg_res.strategy, "markdown_negotiated");
    assert_eq!(neg_res.title.as_deref(), Some("Negotiated Markdown"));
    assert!(neg_res
        .content
        .contains("Served directly via Accept header."));

    // 5. SourceMode::Literal and OutputFormat::Html bypass HTTP Link and HTML <link> mirrors.
    let none_link = fetch_document(
        &ctx,
        &server.url("/link-header"),
        &FetchOptions {
            render: RenderMode::Cronet,
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_ne!(none_link.strategy, "markdown_mirror");
    assert!(none_link.content.contains("Heavy HTML page."));

    let html_alt = fetch_document(
        &ctx,
        &server.url("/html-alternate"),
        &FetchOptions {
            extract: ExtractOptions {
                format: OutputFormat::Html,
                ..Default::default()
            },
            ..auto_opts.clone()
        },
    )
    .await
    .unwrap();
    assert_ne!(html_alt.strategy, "markdown_mirror");
    assert!(html_alt.content.contains("HTML fallback body."));

    // 6. Binary PNG/NUL payload disguised as text/markdown mirror is rejected and falls back to HTML.
    let bin_fallback = fetch_document(&ctx, &server.url("/binary-mirror"), &auto_opts)
        .await
        .unwrap();
    assert_ne!(bin_fallback.strategy, "markdown_mirror");
    assert!(bin_fallback.content.contains("Safe HTML fallback."));
    let challenge = fetch_document(&ctx, &server.url("/challenged-mirror"), &auto_opts)
        .await
        .unwrap_err();
    assert_eq!(challenge.exit_code(), 2);
    assert!(matches!(
        challenge,
        FetchError::Challenge { status: 503, url, .. } if url == server.url("/mirrors/challenge.md")
    ));
}

#[tokio::test]
async fn adversarial_source_mirror_404_binary_fallback_ssrf_and_forge_binary_skip() {
    for skipped in [
        "https://github.com/org/repo/blob/main/assets/logo.png",
        "https://github.com/org/repo/blob/main/dist/archive.zip",
        "https://gitlab.com/group/sub/proj/-/blob/main/paper.pdf",
        "https://gist.github.com/user/abcd1234/revisions",
        "https://gist.github.com/user/short",
    ] {
        let u = url::Url::parse(skipped).unwrap();
        assert!(
            resolve_raw_source_candidate(&u).is_none(),
            "expected {skipped} to be skipped"
        );
    }
    let gl = url::Url::parse("https://gitlab.com/a/b/proj/-/blob/main/Dockerfile").unwrap();
    let gl_cand = resolve_raw_source_candidate(&gl).unwrap();
    assert_eq!(
        gl_cand.raw_url.as_str(),
        "https://gitlab.com/a/b/proj/-/raw/main/Dockerfile"
    );
    assert_eq!(
        gl_cand.kind,
        RawSourceKind::Code {
            language: Some("dockerfile")
        }
    );

    let public_base = url::Url::parse("https://docs.example.com/api/ref").unwrap();
    for bad_link in [
        r#"<http://127.0.0.1/secret.md>; rel="alternate"; type="text/markdown""#,
        r#"<https://169.254.169.254/latest/meta-data/>; rel="alternate"; type="text/markdown""#,
        r#"<https://[::1]/secret.md>; rel="alternate"; type="text/markdown""#,
        r#"<http://docs.example.com/api/ref.md>; rel="alternate"; type="text/markdown""#,
        r#"<https://evil.example.org/api/ref.md>; rel="alternate"; type="text/markdown""#,
    ] {
        assert!(
            parse_markdown_link_header(bad_link, &public_base).is_none(),
            "expected Link header {bad_link} to be rejected"
        );
    }

    let server = MockHttpServer::builder()
        .route(
            "/broken-mirror",
            http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Link", r#"</does-not-exist.md>; rel="alternate"; type="text/markdown""#)],
                b"<html><head><title>Fallback Page</title></head><body><main><p>Original HTML survives 404 mirror.</p></main></body></html>",
            ),
        )
        .route(
            "/binary-mirror",
            http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Link", r#"</png-as-md.md>; rel="alternate"; type="text/markdown""#)],
                b"<html><head><title>Binary Mirror Fallback</title></head><body><main><p>Original HTML survives binary mirror.</p></main></body></html>",
            ),
        )
        .route(
            "/png-as-md.md",
            resp("200 OK", "text/markdown; charset=utf-8", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
        )
        .start()
        .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Auto,
        ..Default::default()
    };

    let res404 = fetch_document(&ctx, &server.url("/broken-mirror"), &opts)
        .await
        .unwrap();
    assert_ne!(res404.strategy, "markdown_mirror");
    assert!(res404
        .content
        .contains("Original HTML survives 404 mirror."));

    let res_bin = fetch_document(&ctx, &server.url("/binary-mirror"), &opts)
        .await
        .unwrap();
    assert_ne!(res_bin.strategy, "markdown_mirror");
    assert!(res_bin
        .content
        .contains("Original HTML survives binary mirror."));
}

#[tokio::test]
async fn fetch_staged_asset_and_session_clear_artifact_lifecycle() {
    use pleb::artifacts::{evict_artifacts_over_budget, stage_artifact};
    use pleb::context::clear_state_dir;

    let server = MockHttpServer::builder()
        .route(
            "/chart.png",
            resp(
                "200 OK",
                "image/png",
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
            ),
        )
        .route(
            "/soft404.png",
            resp(
                "200 OK",
                "image/png",
                b"<html><body>Not found</body></html>",
            ),
        )
        .start()
        .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    let staged = fetch_staged_asset(
        &ctx,
        &server.url("/chart.png"),
        Some(&server.url("/article")),
        false,
    )
    .await
    .unwrap();
    assert_eq!(staged.status_code, 200);
    assert_eq!(staged.byte_count, 16);
    assert_eq!(
        staged.acquired_sha256,
        pleb::sha256_hex(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
    );
    assert_eq!(staged.content_type.as_deref(), Some("image/png"));
    let staged_path = PathBuf::from(&staged.staged_path);
    assert!(staged_path.exists());
    assert!(staged_path.starts_with(state_dir.join("artifacts")));

    let err = fetch_staged_asset(&ctx, &server.url("/soft404.png"), None, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disguised HTML"));

    let err_404 = fetch_staged_asset(&ctx, &server.url("/nope.png"), None, false)
        .await
        .unwrap_err();
    assert!(matches!(err_404, FetchError::HttpError { status: 404, .. }));

    let u2 = url::Url::parse(&server.url("/second.png")).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let staged2 = stage_artifact(
        state_dir.path(),
        &u2,
        Some("image/png"),
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR2",
        None,
    )
    .unwrap();
    let evicted =
        evict_artifacts_over_budget(&state_dir.join("artifacts"), 20, Some(&staged2.path)).unwrap();
    assert_eq!(evicted, 1);
    assert!(!staged_path.exists());
    assert!(staged2.path.exists());

    clear_state_dir(state_dir.path()).unwrap();
    assert!(!state_dir.join("artifacts").exists());
}

#[test]
fn adversarial_artifact_staging_traversal_bom_html_magic_mismatch_and_perms() {
    use pleb::artifacts::stage_artifact;
    use pleb::extract::ResourceKind;

    let state_dir = TempStateDir::new();
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    let nasty_url = url::Url::parse(
        "https://cdn.example.com/..%2F..%2Fetc%2Fpasswd_0123456789_0123456789_0123456789_0123456789.png",
    )
    .unwrap();
    let staged = stage_artifact(
        state_dir.path(),
        &nasty_url,
        Some("image/png"),
        png,
        Some(ResourceKind::Diagram),
    )
    .unwrap();
    assert_eq!(staged.path.parent().unwrap(), state_dir.join("artifacts"));
    let fname = staged.path.file_name().unwrap().to_str().unwrap();
    assert!(!fname.contains(".."));
    assert!(!fname.contains('/'));
    let (hash_part, rest) = fname.split_once('-').unwrap();
    assert_eq!(hash_part, staged.acquired_sha256);
    assert_eq!(hash_part, pleb::sha256_hex(png));
    let stem_part = rest.strip_suffix(".png").unwrap();
    assert!(stem_part.len() <= 40, "stem exceeded 40 chars: {stem_part}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&staged.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "staged artifact must be 0o600, got {mode:o}");
    }

    let pdf_url = url::Url::parse("https://docs.example.com/spec.pdf").unwrap();
    let bom_html = b"\xEF\xBB\xBF  \n<HTML><body>Access Denied</body></HTML>";
    assert!(
        stage_artifact(
            state_dir.path(),
            &pdf_url,
            Some("application/pdf"),
            bom_html,
            Some(ResourceKind::Document)
        )
        .is_err(),
        "BOM-prefixed HTML disguised as PDF must be rejected"
    );

    let jpeg = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    assert!(
        stage_artifact(
            state_dir.path(),
            &nasty_url,
            Some("image/png"),
            jpeg,
            Some(ResourceKind::Image)
        )
        .is_err(),
        "JPEG payload claiming image/png must be rejected"
    );

    let octet_url = url::Url::parse("https://cdn.example.com/download?id=42").unwrap();
    let pdf_staged = stage_artifact(
        state_dir.path(),
        &octet_url,
        Some("application/octet-stream"),
        b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n",
        None,
    )
    .unwrap();
    assert_eq!(
        pdf_staged.path.extension().and_then(|e| e.to_str()),
        Some("pdf")
    );
    assert_eq!(pdf_staged.content_type.as_deref(), Some("application/pdf"));
}

const UNMOUNTED_HTML: &[u8] = br#"<main><h1>Plans</h1>
    <div role="tablist">
        <button role="tab" aria-selected="true">Basic</button>
        <button role="tab" aria-selected="false" aria-controls="pro">Pro</button>
    </div>
    <p>Basic plan includes unlimited reading.</p></main>"#;

async fn spawn_escalation_origin_server() -> MockHttpServer {
    MockHttpServer::spawn(|req| match req.path.as_str() {
        "/unmounted" => resp("200 OK", "text/html", UNMOUNTED_HTML),
        "/busy-tab" => resp("200 OK", "text/html", include_bytes!("corpus/frontier_busy_tab_report.html")),
        "/sign-in-required" => resp("200 OK", "text/html", include_bytes!("corpus/frontier_login_before_shell.html")),
        "/blocked-page" => resp("403 Forbidden", "text/html", b"<html><body>Access Denied</body></html>"),
        "/js-shell" => resp(
            "200 OK",
            "text/html",
            br#"<html><head><title>App</title></head><body><div id="root"></div><script>window.__APP__=1</script><noscript>Please enable JavaScript</noscript></body></html>"#,
        ),
        "/challenge" => resp(
            "403 Forbidden",
            "text/html",
            b"<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing... /cdn-cgi/challenge-platform/</body></html>",
        ),
        _ => resp("200 OK", "text/html", b"<html><head><title>Origin</title></head><body><main>Plain HTML</main></body></html>"),
    })
    .await
}

#[tokio::test]
async fn fetch_cdp_render_escalation_challenge_proxy_and_batch() {
    let state_dir = TempStateDir::new();
    let origin = spawn_escalation_origin_server().await;
    let cdp = MockCdpServer::spawn(
        "<html><head><title>CDP Rendered</title></head><body><main><h1>CDP Content</h1><p>Hydrated article body with substantial text.</p></main></body></html>",
    )
    .await;
    let cdp_ws = cdp.ws_url();

    let make_ctx = |dir: &Path| {
        RuntimeContext::new(RuntimeConfig {
            cdp_url: Some(cdp_ws.clone()),
            cdp_timeout: Duration::from_secs(5),
            ..test_runtime_config(dir)
        })
        .unwrap()
    };
    let ctx = Arc::new(make_ctx(state_dir.path()));

    // 1. Direct RenderMode::Cdp returns CDP strategy without training Auto routing.
    let direct = fetch_document(
        &ctx,
        &origin.url("/plain"),
        &FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(direct.strategy, "cdp");
    assert!(!direct.escalated);
    assert!(direct.content.contains("Hydrated article body"));

    let key = |path: &str| SiteCache::key(&url::Url::parse(&origin.url(path)).unwrap());
    assert!(ctx.site_cache.get(&key("/plain")).is_none());
    let organic = fetch_document(&ctx, &origin.url("/blocked-page"), &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(organic.strategy, "cdp");
    assert!(organic.escalated);
    assert_eq!(
        ctx.site_cache.get(&key("/blocked-page")).unwrap().strategy,
        "cdp"
    );
    assert!(ctx.site_cache.get(&key("/plain")).is_none());
    let cached_hit = fetch_document(
        &ctx,
        &origin.url("/blocked-page/sibling"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(cached_hit.strategy, "cdp");
    assert!(!cached_hit.escalated);

    // 2. Cold RenderMode::Auto escalates on 403 Blocked and 200 JavaScriptShell when CDP is available.
    let blocked_dir = TempStateDir::new();
    let blocked_esc = fetch_document(
        &make_ctx(blocked_dir.path()),
        &origin.url("/blocked-page"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(blocked_esc.strategy, "cdp");
    assert!(blocked_esc.escalated);

    let js_dir = TempStateDir::new();
    let js_ctx = make_ctx(js_dir.path());
    let js_esc = fetch_document(&js_ctx, &origin.url("/js-shell"), &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(js_esc.strategy, "cdp");
    assert!(js_esc.escalated);

    // Partial HTTP 200 must not certify absence or teach a successful strategy.
    let partial = fetch_document(
        &js_ctx,
        &origin.url("/busy-tab"),
        &FetchOptions {
            render: RenderMode::Cronet,
            extract: ExtractOptions {
                find: Some("8192 rows".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        partial.content_outcome,
        pleb::policy::ContentOutcome::IncompleteShell
    );
    let search = partial.find_result.unwrap();
    assert!(!search.complete && !search.certified_absent);
    assert!(js_ctx.site_cache.get(&key("/busy-tab")).is_none());
    let hydrated = fetch_document(&js_ctx, &origin.url("/busy-tab"), &FetchOptions::default())
        .await
        .unwrap();
    assert!(hydrated.escalated && hydrated.content.contains("Hydrated article body"));
    assert_eq!(
        js_ctx.site_cache.get(&key("/busy-tab")).unwrap().strategy,
        "cdp"
    );

    let wall = fetch_document(
        &js_ctx,
        &origin.url("/sign-in-required"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        wall.block_reason(),
        Some(pleb::policy::BlockReason::LoginWall)
    );
    assert!(js_ctx.site_cache.get(&key("/sign-in-required")).is_none());

    // 3. Challenge fast-fail exits with FetchError::Challenge without bypassing via CDP.
    let chal_dir = TempStateDir::new();
    let challenge_err = fetch_document(
        &make_ctx(chal_dir.path()),
        &origin.url("/challenge"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(challenge_err, FetchError::Challenge { .. }));
    assert_eq!(challenge_err.exit_code(), 2);

    // 4. Proxy blocks CDP explicitly and suppresses CDP in Auto.
    let proxy_state = TempStateDir::new();
    let proxy_ctx = RuntimeContext::new(RuntimeConfig {
        cdp_url: Some(cdp_ws),
        proxy: ProxyPolicy::Explicit("http://127.0.0.1:18080".to_string()),
        ..test_runtime_config(proxy_state.path())
    })
    .unwrap();
    let proxy_err = fetch_document(
        &proxy_ctx,
        &origin.url("/plain"),
        &FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(proxy_err, FetchError::CdpUnavailable(_)));

    // 5. Batch fetch propagates CDP metadata in metadata_only mode.
    let batch = fetch_batch(
        ctx.clone(),
        vec![origin.url("/plain")],
        BatchFetchOptions {
            fetch: FetchOptions {
                render: RenderMode::Cdp,
                ..Default::default()
            },
            concurrency: 1,
            metadata_only: true,
        },
        |_, _| {},
    )
    .await;
    assert_eq!(batch.len(), 1);
    match &batch[0].1 {
        BatchItemResult::Success(item) => {
            assert_eq!(item.strategy, "cdp");
            assert_eq!(item.title.as_deref(), Some("CDP Rendered"));
            assert!(item.content.is_none());
        }
        BatchItemResult::Failure(f) => panic!("unexpected batch failure: {f:?}"),
    }
}

#[tokio::test]
async fn adversarial_fetch_cdp_timeout_cache_and_unsigned_wba() {
    use pleb::auth::{set_credential, CredentialProvider, CredentialStorage};

    const ADVERSARIAL_CDP_HTML: &str = concat!(
        "<html><head><title>Dining</title></head><body>",
        "<main><h1>Dining Guide</h1>",
        "<p>Reserve safely without form chrome. Our kitchen serves seasonal tasting menus ",
        "every evening from five until ten, with vegetarian and gluten-free pairings ",
        "prepared fresh to order by our culinary team in the main dining room.</p>",
        "<p>Walk-in seating remains available at the chef counter throughout dinner service, ",
        "and private dining tables for celebrations can accommodate larger parties upon ",
        "advance request with forty-eight hours notice before your preferred date.</p>",
        "</main></body></html>"
    );

    let http = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/robots.txt" => resp("200 OK", "text/plain", b"User-agent: *\nAllow: /\n"),
        "/blocked" => resp(
            "403 Forbidden",
            "text/html",
            b"<html><body>Blocked Origin</body></html>",
        ),
        _ => resp(
            "200 OK",
            "text/html",
            b"<html><head><title>Plain</title></head><body><main>Plain Origin</main></body></html>",
        ),
    })
    .await;
    let nav_delay_ms = Arc::new(AtomicU64::new(0));
    let cdp = MockCdpServer::builder(ADVERSARIAL_CDP_HTML)
        .nav_delay(Arc::clone(&nav_delay_ms))
        .start()
        .await;
    let state_dir = TempStateDir::new();

    set_credential(
        state_dir.path(),
        CredentialProvider::WebBotAuthJwk,
        r#"{"crv":"Ed25519","d":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A","kty":"OKP","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#,
        CredentialStorage::File,
    )
    .unwrap();
    set_credential(
        state_dir.path(),
        CredentialProvider::WebBotAuthAgent,
        "https://agent.example.com",
        CredentialStorage::File,
    )
    .unwrap();

    let ctx = RuntimeContext::new(RuntimeConfig {
        cdp_url: Some(cdp.ws_url()),
        cdp_timeout: Duration::from_secs(5),
        no_web_bot_auth: false,
        ..test_runtime_config(state_dir.path())
    })
    .unwrap();

    let rendered = fetch_document(
        &ctx,
        &http.url("/plain"),
        &FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(rendered.strategy, "cdp");
    assert!(rendered.content.contains("Dining Guide"));

    let _plain_ok = fetch_document(
        &ctx,
        &http.url("/plain"),
        &FetchOptions {
            render: RenderMode::Cronet,
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for hdrs in cdp.handshake_headers() {
        for forbidden in ["signature", "signature-input", "signature-agent"] {
            assert!(
                !hdrs.contains_key(forbidden),
                "CDP WebSocket handshake leaked WBA header {forbidden}"
            );
        }
    }
    let http_log = http.recorded();
    assert!(http_log.iter().any(|r| r.path == "/robots.txt"));
    assert!(http_log.iter().any(|r| r.path == "/plain"));
    for req in http_log {
        for forbidden in ["signature", "signature-input", "signature-agent"] {
            assert!(
                req.header(forbidden).is_none(),
                "plaintext http://{} leaked WBA header {forbidden}",
                req.path
            );
        }
    }

    let timeout_dir = TempStateDir::new();
    let timeout_ctx = RuntimeContext::new(RuntimeConfig {
        cdp_url: Some(cdp.ws_url()),
        cdp_timeout: Duration::from_millis(150),
        ..test_runtime_config(timeout_dir.path())
    })
    .unwrap();
    nav_delay_ms.store(500, Ordering::Relaxed);
    let key = SiteCache::key(&url::Url::parse(&http.url("/blocked")).unwrap());
    for hint in ["cef", "cdp"] {
        timeout_ctx.site_cache.record(&key, hint);
        let error = fetch_document(
            &timeout_ctx,
            &http.url("/blocked"),
            &FetchOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, FetchError::Blocked { .. }));
        assert!(timeout_ctx.site_cache.get(&key).is_none(), "{hint}");
    }
}

#[tokio::test]
async fn typed_outcomes_representation_identity_crawl_fidelity_and_rendered_shell_guard() {
    const UNHYDRATED_SHELL: &str = r#"<!doctype html><html><head><title>App</title></head><body><div id="root"></div><script src="/a.js"></script><script src="/b.js"></script><script src="/c.js"></script></body></html>"#;
    const MIRROR_MD: &str =
        "# Guide Mirror\n\nLossless markdown representation with [spec](./spec.md).\n";
    let long_prose = format!(
        "<!doctype html><html><head><title>Long Doc</title></head><body><main><h1>Long Doc</h1><p>{}</p></main></body></html>",
        "Structured verification paragraph explaining API version qualifiers and constraints. ".repeat(220)
    );
    let long_prose_srv = Arc::new(long_prose);

    let http = MockHttpServer::spawn(move |req| {
        let origin = &req.base_url;
        match req.path.as_str() {
            "/guide" => http_html(format!(
                r#"<!doctype html><html><head><title>Guide</title><link rel="alternate" type="text/markdown" href="{origin}/guide.md"></head><body><main><h1>Guide</h1><p>HTML body that is long enough to classify as complete without escalation. {}</p></main></body></html>"#,
                "Detailed guide text. ".repeat(40)
            )),
            "/guide.md" => resp("200 OK", "text/markdown; charset=utf-8", MIRROR_MD.as_bytes()),
            "/shell" => http_html(UNHYDRATED_SHELL),
            "/resources" => http_html(format!(
                r#"<!doctype html><html><head><title>Res</title></head><body><main><h1>Architecture</h1><figure><img src="{origin}/arch.png" width="800" height="400" alt="Architecture diagram"><figcaption>Pipeline Diagram</figcaption></figure><p>{}</p></main></body></html>"#,
                "Substantial architecture narrative text. ".repeat(30)
            )),
            "/arch.png" => resp("200 OK", "image/png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
            "/crawl-seed" => http_html(format!(
                r#"<!doctype html><html><head><title>Seed</title></head><body><main><h1>Seed</h1><p>{}</p><a href="{origin}/long-child">Long</a> <a href="{origin}/shell">Shell</a> <a href="{origin}/missing-child">Missing</a></main></body></html>"#,
                "Seed page content explaining crawl structure. ".repeat(25)
            )),
            "/long-child" => http_html(long_prose_srv.as_bytes()),
            _ => resp("404 Not Found", "text/plain", b"not found"),
        }
    })
    .await;
    let cdp = MockCdpServer::spawn(UNHYDRATED_SHELL).await;

    // A. Post-render unhydrated JavaScript shell must surface IncompleteShell + warning and NOT cache "cdp".
    let cdp_dir = TempStateDir::new();
    let cdp_ctx = RuntimeContext::new(RuntimeConfig {
        cdp_url: Some(cdp.ws_url()),
        cdp_timeout: Duration::from_secs(5),
        ..test_runtime_config(cdp_dir.path())
    })
    .unwrap();
    let rendered_shell = fetch_document(
        &cdp_ctx,
        &http.url("/shell"),
        &FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(rendered_shell.strategy, "cdp");
    assert_eq!(
        rendered_shell.content_outcome,
        ContentOutcome::IncompleteShell
    );
    assert_eq!(
        rendered_shell.acquired_sha256,
        sha256_hex(UNHYDRATED_SHELL.as_bytes())
    );
    assert!(rendered_shell
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("remained unhydrated after CDP render")));
    let shell_key = SiteCache::key(&url::Url::parse(&http.url("/shell")).unwrap());
    assert!(
        cdp_ctx.site_cache.get(&shell_key).is_none(),
        "post-render unhydrated shell must not poison site_cache"
    );

    // B. Network-only unrendered shell must surface IncompleteShell and keep the learned browser.
    let net_dir = TempStateDir::new();
    let net_ctx = test_context(&net_dir);
    net_ctx.site_cache.record(&shell_key, "cef");
    let net_shell = fetch_document(&net_ctx, &http.url("/shell"), &cronet_opts())
        .await
        .unwrap();
    assert_eq!(net_shell.content_outcome, ContentOutcome::IncompleteShell);
    assert!(net_shell.warning.is_some());
    assert!(
        net_ctx.site_cache.get(&shell_key).is_some(),
        "a shell the network could not complete must keep the learned browser"
    );

    // C. Markdown mirror records distinct representation_url and exact acquired_sha256 of mirror bytes.
    let mirror_out = fetch_document(&net_ctx, &http.url("/guide"), &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(mirror_out.strategy, "markdown_mirror");
    assert_eq!(mirror_out.final_url, http.url("/guide"));
    assert_eq!(
        mirror_out.representation_url.as_deref(),
        Some(http.url("/guide.md").as_str())
    );
    assert_eq!(mirror_out.content_outcome, ContentOutcome::Complete);
    assert_eq!(mirror_out.acquired_sha256, sha256_hex(MIRROR_MD.as_bytes()));

    // D. --stage-resources supports exact URL selection and warns on missing/drifted selectors.
    let by_url = fetch_document(
        &net_ctx,
        &http.url("/resources"),
        &FetchOptions {
            stage_resources: vec![http.url("/arch.png"), "r99".to_string()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(by_url.resources[0].staged_path.is_some());
    assert!(by_url
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("r99") && w.contains("not found")));

    // E. Crawl preserves truncation, IncompleteShell outcome/warning, acquired_sha256, and failed_pages.
    let crawl_res = crawl(&net_ctx, &http.url("/crawl-seed"), crawl_opts(1, 5))
        .await
        .unwrap();
    let seed_page = crawl_res
        .pages
        .iter()
        .find(|p| p.url.ends_with("/crawl-seed"))
        .expect("seed page collected");
    assert!(!seed_page.truncated);
    assert_eq!(seed_page.content_outcome, ContentOutcome::Complete);
    assert_eq!(seed_page.acquired_sha256.len(), 64);

    let long_page = crawl_res
        .pages
        .iter()
        .find(|p| p.url.ends_with("/long-child"))
        .expect("long child collected");
    assert!(
        long_page.truncated,
        "10,000-byte crawl cap must preserve truncated=true"
    );
    assert_eq!(long_page.content_outcome, ContentOutcome::Complete);

    let shell_page = crawl_res
        .pages
        .iter()
        .find(|p| p.url.ends_with("/shell"))
        .expect("shell child collected with explicit incomplete_shell outcome");
    assert_eq!(shell_page.content_outcome, ContentOutcome::IncompleteShell);
    assert!(shell_page.warning.is_some());

    assert_eq!(crawl_res.failed_pages.len(), 1);
    assert!(crawl_res.failed_pages[0].url.ends_with("/missing-child"));
    assert_eq!(crawl_res.failed_pages[0].kind, "http_error");
    assert_eq!(crawl_res.failed_pages[0].depth, 1);
}

#[tokio::test]
async fn network_error_http1_fallback_and_browser_escalation_guards() {
    // Cronet performs 1 internal retry (2 attempts total); direct reqwest performs 1 attempt.
    let primary_attempts: usize = if cfg!(feature = "cronet") { 2 } else { 1 };
    let counts: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let counts_srv = Arc::clone(&counts);
    let http = MockHttpServer::spawn(move |req| {
        let hit = {
            let mut map = counts_srv.lock().unwrap();
            let e = map.entry(req.path.clone()).or_insert(0);
            let cur = *e;
            *e += 1;
            cur
        };
        match req.path.as_str() {
            "/recover-h1" if hit < primary_attempts => MockHttpResponse::drop_socket(),
            "/recover-h1" => http_html(
                "<html><head><title>HTTP1 OK</title></head><body><main><p>Recovered via HTTP/1.1 fallback.</p></main></body></html>",
            )
            .into(),
            "/drop-always" | "/drop-escalate" => MockHttpResponse::drop_socket(),
            "/akamai-cronet-only" | "/akamai-auto" if hit < primary_attempts => MockHttpResponse::drop_socket(),
            "/akamai-cronet-only" | "/akamai-auto" => http_response(
                "403 Forbidden",
                "text/html",
                &[("Server", "AkamaiGHost")],
                b"<html><head><title>Blocked</title></head><body>Access Denied</body></html>",
            )
            .into(),
            "/challenge-h1" if hit < primary_attempts => MockHttpResponse::drop_socket(),
            "/challenge-h1" => http_response("403 Forbidden", "", &[("CF-Mitigated", "challenge")], b"").into(),
            "/rate-limit-h1" if hit < primary_attempts => MockHttpResponse::drop_socket(),
            "/rate-limit-h1" => http_response(
                "429 Too Many Requests",
                "text/html",
                &[("Retry-After", "60")],
                b"<html><head><title>Too Many Requests</title></head><body>Slow down</body></html>",
            )
            .into(),
            _ => MockHttpResponse::text("404 Not Found", "missing"),
        }
    })
    .await;
    let cdp = MockCdpServer::spawn(
        "<!doctype html><html><head><title>CDP Recovered</title></head><body><main><h1>Recovered</h1><p>Browser escalation recovered after primary transport reset.</p></main></body></html>",
    )
    .await;
    let cdp_ws = cdp.ws_url();

    let cronet_dir = TempStateDir::new();
    let cronet_ctx = test_context(&cronet_dir);
    let opts = cronet_opts();

    // 1. Bounded 1x HTTP/1.1 fallback recovers after primary exhausts retries.
    let recovered = fetch_document(&cronet_ctx, &http.url("/recover-h1"), &opts)
        .await
        .expect("HTTP/1.1 fallback should recover after repeated primary resets");
    assert_eq!(recovered.status_code, 200);
    assert_eq!(recovered.strategy, "http1");
    assert!(recovered.escalated);
    assert!(recovered
        .content
        .contains("Recovered via HTTP/1.1 fallback."));
    assert_eq!(http.hits_for("/recover-h1"), primary_attempts + 1);

    // 2. Persistent drops obey the 1x fallback guard and fail with FetchError::Transport.
    let drop_err = fetch_document(&cronet_ctx, &http.url("/drop-always"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(drop_err, FetchError::Transport(_)));
    assert_eq!(drop_err.exit_code(), 7);
    assert_eq!(http.hits_for("/drop-always"), primary_attempts + 1);

    // 3. Under RenderMode::Cronet, Cronet reset + Akamai h1 403 preserves primary Transport error.
    let akamai_cronet_err = fetch_document(&cronet_ctx, &http.url("/akamai-cronet-only"), &opts)
        .await
        .unwrap_err();
    if cfg!(feature = "cronet") {
        assert!(
            matches!(akamai_cronet_err, FetchError::Transport(_)),
            "expected primary Cronet Transport error, got: {akamai_cronet_err:?}"
        );
        assert_eq!(akamai_cronet_err.exit_code(), 7);
    } else {
        assert!(matches!(
            akamai_cronet_err,
            FetchError::Blocked { status: 403, .. }
        ));
    }
    assert_eq!(http.hits_for("/akamai-cronet-only"), primary_attempts + 1);

    let challenge = fetch_document(&cronet_ctx, &http.url("/challenge-h1"), &opts)
        .await
        .unwrap_err();
    assert_eq!(challenge.exit_code(), 2);
    assert!(matches!(
        challenge,
        FetchError::Challenge { status: 403, .. }
    ));
    assert_eq!(http.hits_for("/challenge-h1"), primary_attempts + 1);

    let rate_limit = fetch_document(&cronet_ctx, &http.url("/rate-limit-h1"), &opts)
        .await
        .unwrap_err();
    match rate_limit {
        FetchError::Blocked {
            status: 429,
            reason: pleb::policy::BlockReason::RateLimited,
            ref detail,
            ..
        } => {
            assert!(
                detail.contains("Retry-After: 60s") && detail.contains("retry-after=60"),
                "expected Retry-After interval in 429 detail, got: {detail}"
            );
        }
        other => panic!("expected Blocked(429, RateLimited), got: {other:?}"),
    }
    assert_eq!(http.hits_for("/rate-limit-h1"), primary_attempts + 1);

    // 4. Connection refused must NOT invoke browser escalation.
    let closed_addr = unused_loopback_addr().await;
    let make_auto_ctx = |dir: &Path| {
        RuntimeContext::new(RuntimeConfig {
            cdp_url: Some(cdp_ws.clone()),
            cdp_timeout: Duration::from_secs(5),
            ..test_runtime_config(dir)
        })
        .unwrap()
    };
    let auto_dir_refused = TempStateDir::new();
    let refused_err = fetch_document(
        &make_auto_ctx(auto_dir_refused.path()),
        &format!("http://{closed_addr}/"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused_err, FetchError::Transport(_)));
    assert_eq!(
        cdp.session_hits(),
        0,
        "connection refused must not escalate to browser renderer"
    );

    // 5. RenderMode::Auto escalates when primary resets and h1 gets Akamai 403.
    let auto_dir_akamai = TempStateDir::new();
    let akamai_recovered = fetch_document(
        &make_auto_ctx(auto_dir_akamai.path()),
        &http.url("/akamai-auto"),
        &FetchOptions::default(),
    )
    .await
    .expect("Auto mode should escalate to CDP after Cronet reset + Akamai h1 403");
    assert_eq!(akamai_recovered.strategy, "cdp");
    assert!(akamai_recovered.escalated);
    assert!(akamai_recovered
        .content
        .contains("Browser escalation recovered"));
    assert_eq!(http.hits_for("/akamai-auto"), primary_attempts + 1);
    assert_eq!(cdp.session_hits(), 1);

    // 6. RenderMode::Auto escalates when both primary and HTTP/1.1 fallback drop.
    let auto_dir_drop = TempStateDir::new();
    let drop_recovered = fetch_document(
        &make_auto_ctx(auto_dir_drop.path()),
        &http.url("/drop-escalate"),
        &FetchOptions::default(),
    )
    .await
    .expect("Auto mode should escalate to CDP when both primary and HTTP/1.1 drop");
    assert_eq!(drop_recovered.strategy, "cdp");
    assert!(drop_recovered.escalated);
    assert!(drop_recovered
        .content
        .contains("Browser escalation recovered"));
    assert_eq!(http.hits_for("/drop-escalate"), primary_attempts + 1);
    assert_eq!(cdp.session_hits(), 2);
}

struct MultiPageDocsFixture {
    _canonical: MockHttpServer,
    _seed: MockHttpServer,
    seed_url: String,
    canonical_base: String,
    completed_aliases: Arc<Mutex<Vec<String>>>,
}

async fn spawn_multipage_docs_fixture(invert_delays: bool) -> MultiPageDocsFixture {
    let completed_aliases = Arc::new(Mutex::new(Vec::new()));
    let completions_srv = Arc::clone(&completed_aliases);
    let mut long_sections = String::from(
        "<html><head><title>Rate Limits Guide</title></head><body><main><h1>Rate Limits</h1>",
    );
    for idx in 1..=7 {
        long_sections.push_str(&format!(
            "<h2>Section {idx}: Standard Policy</h2><p>{}</p>",
            format!("Standard rate limiting narrative for section {idx}. ").repeat(32)
        ));
    }
    long_sections.push_str(
        "<h2>Section 8: Burst Quota Recovery</h2>\
         <p>Governing recovery token: RETRY_BUDGET_TOKEN=7741 after exponential backoff.</p>\
         </main></body></html>",
    );
    let long_sections = Arc::new(long_sections);

    let canonical = MockHttpServer::spawn(move |req| {
        let base = &req.base_url;
        let delay_ms = match (req.path.as_str(), invert_delays) {
            ("/docs/alias-one", false) => 350,
            ("/docs/alias-one", true) => 5,
            ("/docs/alias-two", false) => 60,
            ("/docs/alias-two", true) => 350,
            ("/docs/dataset?view=prod", false) => 20,
            ("/docs/dataset?view=prod", true) => 130,
            ("/docs/dataset?view=staging", false) => 5,
            ("/docs/dataset?view=staging", true) => 70,
            _ => 0,
        };
        let bytes = match req.path.as_str() {
            "/robots.txt" => resp(
                "200 OK",
                "text/plain",
                format!("User-agent: *\nDisallow: /docs/private\nSitemap: {base}/sitemap.xml\n")
                    .as_bytes(),
            ),
            "/sitemap.xml" => resp(
                "200 OK",
                "application/xml",
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                    <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
                      <url><loc>{base}/docs/index</loc></url>
                      <url><loc>{base}/docs/sitemap-only</loc></url>
                      <url><loc>{base}/docs/spec.pdf</loc></url>
                      <url><loc>{base}/docs/metrics.csv</loc></url>
                      <url><loc>{base}/docs/private</loc></url>
                    </urlset>"#
                )
                .as_bytes(),
            ),
            "/docs/index" => html_page(
                "Docs Index",
                r#"<h1>Documentation Index</h1>
                <a href="/docs/alias-one">Legacy Rate Limit Path</a>
                <a href="/docs/alias-two?utm_source=nav">Alternate Rate Limit Path</a>
                <a href="/docs/dataset?view=prod">Prod Dataset</a>
                <a href="/docs/dataset/?view=prod&amp;utm_medium=banner">Prod Dataset Duplicate</a>
                <a href="/docs/dataset?view=staging">Staging Dataset</a>
                <a href="/docs/broken-404">Broken 404</a>
                <a href="/docs/broken-500">Broken 500</a>
                <a href="/docs/spec.pdf">API Spec PDF</a>
                <a href="/docs/metrics.csv">Latency CSV</a>
                <a href="/docs/private">Private Guide</a>
                <a href="https://external.example.com/outside">External</a>"#,
            ),
            "/docs/alias-one" | "/docs/alias-two" => {
                http_redirect("301 Moved Permanently", &format!("{base}/docs/rate-limits"))
            }
            "/docs/rate-limits" => http_html(long_sections.as_bytes()),
            "/docs/dataset?view=prod" => {
                html_page("Prod Dataset", "<p>Prod cluster throughput: 9100 rps.</p>")
            }
            "/docs/dataset?view=staging" => html_page(
                "Staging Dataset",
                "<p>Staging cluster throughput: 1200 rps.</p>",
            ),
            "/docs/sitemap-only" => html_page("Sitemap Page", "<p>Discovered from sitemap.</p>"),
            "/docs/spec.pdf" => resp("200 OK", "application/pdf", b"%PDF-1.4\n%%EOF\n"),
            "/docs/metrics.csv" => resp("200 OK", "text/csv", b"region,p99_ms\nus-west,42\n"),
            "/docs/broken-500" => resp("500 Internal Server Error", "text/plain", b"server error"),
            _ => resp("404 Not Found", "text/plain", b"missing"),
        };
        let mut r = MockHttpResponse::raw(bytes).delay(Duration::from_millis(delay_ms));
        if matches!(req.path.as_str(), "/docs/alias-one" | "/docs/alias-two") {
            let completions = Arc::clone(&completions_srv);
            let p = req.path.clone();
            r = r.after_write(move |ok| {
                if ok {
                    completions.lock().unwrap().push(p);
                }
            });
        }
        r
    })
    .await;
    let redirect_target = canonical.url("/docs/index");
    let seed =
        MockHttpServer::spawn(move |_| http_redirect("301 Moved Permanently", &redirect_target))
            .await;
    let seed_url = seed.url("/start");
    let canonical_base = canonical.base_url().to_string();
    MultiPageDocsFixture {
        _canonical: canonical,
        _seed: seed,
        seed_url,
        canonical_base,
        completed_aliases,
    }
}

#[tokio::test]
async fn wave1_multipage_docs_fixture_and_wave2_unification_determinism() {
    let normal = spawn_multipage_docs_fixture(false).await;
    let inverted = spawn_multipage_docs_fixture(true).await;

    let run_crawl_and_map = |fixture: &MultiPageDocsFixture| {
        let seed_url = fixture.seed_url.clone();
        let completed_aliases = Arc::clone(&fixture.completed_aliases);
        async move {
            let state_dir = TempStateDir::new();
            let ctx = test_context(&state_dir);
            let crawl_res = crawl(
                &ctx,
                &seed_url,
                CrawlOptions {
                    max_depth: 1,
                    max_pages: 10,
                    respect_robots: true,
                    path_filter: Some("/docs".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let crawl_completion_order = completed_aliases.lock().unwrap().clone();
            let map_res = map(
                &ctx,
                &seed_url,
                MapOptions {
                    limit: 50,
                    use_sitemap: true,
                    respect_robots: true,
                    path_filter: Some("/docs".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            (crawl_res, map_res, crawl_completion_order)
        }
    };

    let (crawl_a, map_a, order_a) = run_crawl_and_map(&normal).await;
    let (crawl_b, map_b, order_b) = run_crawl_and_map(&inverted).await;
    assert_eq!(order_a, ["/docs/alias-two", "/docs/alias-one"]);
    assert_eq!(order_b, ["/docs/alias-one", "/docs/alias-two"]);

    assert_eq!(normal._canonical.hits_for("/docs/spec.pdf"), 0);
    assert_eq!(normal._canonical.hits_for("/docs/metrics.csv"), 0);
    assert_eq!(inverted._canonical.hits_for("/docs/spec.pdf"), 0);
    assert_eq!(inverted._canonical.hits_for("/docs/metrics.csv"), 0);
    assert!(normal._canonical.hit_count() > 0);

    let canon = &normal.canonical_base;
    let crawl_urls: Vec<&str> = crawl_a.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        crawl_urls,
        vec![
            format!("{canon}/docs/index"),
            format!("{canon}/docs/rate-limits"),
            format!("{canon}/docs/dataset?view=prod"),
            format!("{canon}/docs/dataset?view=staging"),
        ]
    );
    let rate_limits = &crawl_a.pages[1];
    assert_eq!(
        rate_limits.alias_urls,
        vec![
            format!("{canon}/docs/alias-one"),
            format!("{canon}/docs/alias-two")
        ]
    );
    assert!(
        rate_limits.truncated,
        "default 10 KiB cap truncates late Section 8 evidence (Wave 1 baseline)"
    );
    assert!(!rate_limits.content.contains("RETRY_BUDGET_TOKEN=7741"));
    assert_eq!(crawl_a.stop_reason, TraversalStopReason::FrontierExhausted);
    assert_eq!(crawl_a.remaining_frontier, 0);
    assert_eq!(crawl_a.pages_attempted, 8);
    assert_eq!(crawl_a.failed_pages.len(), 3);
    assert!(crawl_a
        .failed_pages
        .iter()
        .any(|f| f.url.ends_with("/docs/broken-404") && f.kind == "http_error"));
    assert!(crawl_a
        .failed_pages
        .iter()
        .any(|f| f.url.ends_with("/docs/broken-500") && f.kind == "http_error"));
    assert!(crawl_a
        .failed_pages
        .iter()
        .any(|f| f.url.ends_with("/docs/private") && f.kind == "robots_disallowed"));
    assert_eq!(crawl_a.document_leaves.len(), 2);
    assert_eq!(crawl_a.document_leaves[0].kind, DocumentLeafKind::Pdf);
    assert_eq!(
        crawl_a.document_leaves[0].title.as_deref(),
        Some("API Spec PDF")
    );
    assert_eq!(crawl_a.document_leaves[1].kind, DocumentLeafKind::Csv);
    assert_eq!(
        crawl_a.document_leaves[1].title.as_deref(),
        Some("Latency CSV")
    );

    assert_eq!(map_a.seed_final_origin.as_deref(), Some(canon.as_str()));
    assert_eq!(map_a.from_sitemap, 1);
    assert_eq!(map_a.sitemaps_fetched, 1);
    assert_eq!(map_a.stop_reason, TraversalStopReason::FrontierExhausted);
    assert_eq!(
        map_a.urls,
        vec![
            format!("{canon}/docs/index"),
            format!("{canon}/docs/sitemap-only")
        ]
    );
    assert!(map_a.failed_pages.is_empty());
    assert_eq!(map_a.pages_attempted, 1);
    assert_eq!(map_a.document_leaves.len(), 2);
    assert_eq!(map_a.document_leaves[0].kind, DocumentLeafKind::Pdf);
    assert_eq!(map_a.document_leaves[1].kind, DocumentLeafKind::Csv);

    let strip_host = |s: &str, host: &str| s.replace(host, "http://CANON");
    let crawl_sig = |res: &pleb::crawl::CrawlResult, host: &str| {
        (
            res.pages
                .iter()
                .map(|p| {
                    (
                        strip_host(&p.url, host),
                        p.alias_urls
                            .iter()
                            .map(|u| strip_host(u, host))
                            .collect::<Vec<_>>(),
                        p.depth,
                        p.content_bytes,
                        p.truncated,
                    )
                })
                .collect::<Vec<_>>(),
            res.failed_pages
                .iter()
                .map(|f| (strip_host(&f.url, host), f.depth, f.kind.clone()))
                .collect::<Vec<_>>(),
            res.document_leaves
                .iter()
                .map(|l| (strip_host(&l.url, host), l.kind, l.title.clone(), l.depth))
                .collect::<Vec<_>>(),
            res.urls_discovered,
            res.pages_attempted,
            res.remaining_frontier,
            res.stop_reason,
        )
    };
    assert_eq!(
        crawl_sig(&crawl_a, &normal.canonical_base),
        crawl_sig(&crawl_b, &inverted.canonical_base)
    );

    let map_sig = |res: &pleb::crawl::MapResult, host: &str| {
        (
            res.urls
                .iter()
                .map(|u| strip_host(u, host))
                .collect::<Vec<_>>(),
            res.failed_pages
                .iter()
                .map(|f| (strip_host(&f.url, host), f.depth, f.kind.clone()))
                .collect::<Vec<_>>(),
            res.document_leaves
                .iter()
                .map(|l| (strip_host(&l.url, host), l.kind, l.depth))
                .collect::<Vec<_>>(),
            res.from_sitemap,
            res.pages_attempted,
            res.sitemaps_fetched,
            res.stop_reason,
        )
    };
    assert_eq!(
        map_sig(&map_a, &normal.canonical_base),
        map_sig(&map_b, &inverted.canonical_base)
    );
}

#[tokio::test]
async fn wave2_attempt_discovery_output_and_result_budgets() {
    let server = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/failing-hub" => {
            let mut html = String::from("<html><head><title>Hub</title></head><body><main>");
            for i in 1..=20 {
                html.push_str(&format!("<a href=\"/bad-{i:02}\">Bad {i}</a>"));
            }
            html.push_str("</main></body></html>");
            http_html(html)
        }
        "/ok-hub" => html_page(
            "OK Hub",
            r#"<a href="/ok-1">One</a><a href="/ok-2">Two</a><a href="/ok-3">Three</a><a href="/ok-4">Four</a>"#,
        ),
        "/boundary" => resp("200 OK", "text/html", b"<main><p>Boundary seed evidence.</p><a href='/large'>Large</a><a href='/ok-2'>Sibling</a></main>"),
        "/large" => resp("200 OK", "text/html", format!("<main><p>{}</p></main>", "Boundary child evidence. ".repeat(500)).as_bytes()),
        p @ ("/ok-1" | "/ok-2" | "/ok-3" | "/ok-4") => html_page(
            p,
            &format!("<p>{}</p>", "Deterministic body content for budget testing. ".repeat(10)),
        ),
        _ => resp("404 Not Found", "text/plain", b"not found"),
    })
    .await;
    let state_dir = TempStateDir::new();
    let ctx = test_context(&state_dir);

    server.reset_recorded();
    let crawl_attempt_cap = crawl(
        &ctx,
        &server.url("/failing-hub"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 10,
            max_attempts: Some(4),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(crawl_attempt_cap.pages.len(), 1);
    assert_eq!(crawl_attempt_cap.failed_pages.len(), 3);
    assert_eq!(crawl_attempt_cap.pages_attempted, 4);
    assert_eq!(server.hit_count(), 4);
    assert_eq!(crawl_attempt_cap.remaining_frontier, 17);
    assert_eq!(
        crawl_attempt_cap.stop_reason,
        TraversalStopReason::AttemptLimitReached
    );

    server.reset_recorded();
    let map_attempt_cap = map(
        &ctx,
        &server.url("/failing-hub"),
        MapOptions {
            limit: 100,
            use_sitemap: false,
            respect_robots: false,
            max_attempts: 4,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(map_attempt_cap.pages_attempted, 4);
    assert_eq!(server.hit_count(), 4);
    assert_eq!(map_attempt_cap.failed_pages.len(), 3);
    assert_eq!(
        map_attempt_cap.stop_reason,
        TraversalStopReason::AttemptLimitReached
    );

    let crawl_res_cap = crawl(
        &ctx,
        &server.url("/ok-hub"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 2,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(crawl_res_cap.pages.len(), 2);
    assert_eq!(
        crawl_res_cap.stop_reason,
        TraversalStopReason::ResultLimitReached
    );

    let map_res_cap = map(
        &ctx,
        &server.url("/ok-hub"),
        MapOptions {
            limit: 2,
            use_sitemap: false,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(map_res_cap.urls.len(), 2);
    assert_eq!(
        map_res_cap.stop_reason,
        TraversalStopReason::ResultLimitReached
    );

    let crawl_disc_cap = crawl(
        &ctx,
        &server.url("/ok-hub"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 10,
            max_discovered_urls: Some(2),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(crawl_disc_cap.urls_discovered, 2);
    assert_eq!(crawl_disc_cap.pages.len(), 2);
    assert_eq!(
        crawl_disc_cap.stop_reason,
        TraversalStopReason::DiscoveryLimitReached
    );

    let crawl_out_cap = crawl(
        &ctx,
        &server.url("/ok-hub"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 10,
            max_output_bytes: Some(300),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(crawl_out_cap.output_bytes <= 300);
    assert_eq!(
        crawl_out_cap.stop_reason,
        TraversalStopReason::OutputBudgetReached
    );

    let boundary = crawl(
        &ctx,
        &server.url("/boundary"),
        CrawlOptions {
            max_output_bytes: Some(2000),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(boundary.pages.len(), 2);
    assert!(boundary.pages[1].truncated);
    assert!(boundary.pages[1].next_offset.is_some());
    assert!(boundary.output_bytes <= 2000);
    assert_eq!(boundary.remaining_frontier, 1);
}

#[tokio::test]
async fn wave2_authenticated_map_pins_initial_origin_and_sanitizes_failures() {
    let foreign = MockHttpServer::spawn(|_| {
        http_html(r#"<html><body><main><a href="/stolen">Stolen</a></main></body></html>"#)
    })
    .await;
    let redirect_target = foreign.url("/landing");
    let sitemap_redirect = format!("http://localhost:{}/sitemap.xml", foreign.port());
    let seed = MockHttpServer::spawn(move |req| {
        let seed_port = req.port;
        match req.path.as_str() {
            "/uv/sitemap.xml" => resp(
                "200 OK",
                "application/xml",
                format!(
                    "<sitemapindex>\
                     <sitemap><loc>{sitemap_redirect}</loc></sitemap>\
                     <sitemap><loc>http://localhost:{seed_port}/private/child.xml</loc></sitemap>\
                     <sitemap><loc>http://localhost:{seed_port}/uv/redir.xml</loc></sitemap>\
                     <sitemap><loc>http://localhost:{seed_port}/sitemap-redirect</loc></sitemap>\
                     </sitemapindex>"
                )
                .as_bytes(),
            ),
            "/uv/redir.xml" => http_redirect("302 Found", "/private/index.xml"),
            "/private/child.xml" | "/private/index.xml" => {
                resp("200 OK", "application/xml", b"<urlset/>")
            }
            "/sitemap-seed" | "/uv/seed" => resp(
                "200 OK",
                "text/html",
                b"<main>Authenticated sitemap seed</main>",
            ),
            "/robots.txt" => resp(
                "200 OK",
                "text/plain",
                b"User-agent: *\nDisallow: /private/\n",
            ),
            "/sitemap.xml" => http_redirect("302 Found", "/sitemap-redirect"),
            "/sitemap-redirect" => http_redirect("302 Found", &sitemap_redirect),
            _ => http_redirect("302 Found", &redirect_target),
        }
    })
    .await;
    let seed_base = seed.localhost_url();
    let state_dir = TempStateDir::new();
    let pin = pleb::auth::storage_state::CookieDomainPin::parse("localhost").unwrap();
    let jar = pleb::auth::storage_state::PinnedCookieJar::from_json_bytes(
        br#"{"cookies":[{"name":"sid","value":"secret-tok","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
        pin,
    )
    .unwrap();
    let ctx =
        pleb::context::AuthenticatedContext::new(test_runtime_config(state_dir.path()), jar, None);

    let res = map(
        &ctx,
        &format!("{seed_base}/private-secret-path?token=leaked"),
        MapOptions {
            limit: 10,
            use_sitemap: false,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(res.seed_final_origin.as_deref(), Some(seed_base.as_str()));
    assert!(
        res.urls.is_empty(),
        "authenticated map must never adopt cross-origin redirected URLs: {:?}",
        res.urls
    );
    assert_eq!(res.failed_pages.len(), 1);
    assert_eq!(res.failed_pages[0].url, seed_base);
    assert!(!res.failed_pages[0].url.contains("private-secret-path"));
    assert!(!res.failed_pages[0].url.contains("token=leaked"));

    let sitemap = map(
        &ctx,
        &format!("{seed_base}/sitemap-seed"),
        MapOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(sitemap.urls, [format!("{seed_base}/sitemap-seed")]);
    assert_eq!(sitemap.sitemaps_fetched, 0);
    assert_eq!(
        map(&ctx, &format!("{seed_base}/uv/seed"), MapOptions::default())
            .await
            .unwrap()
            .sitemaps_fetched,
        1
    );

    let anon_state = TempStateDir::new();
    let anon = test_context(&anon_state);
    assert_eq!(
        map(
            &anon,
            &format!("{seed_base}/uv/seed"),
            MapOptions::default()
        )
        .await
        .unwrap()
        .sitemaps_fetched,
        1
    );
    assert_eq!(
        seed.hits_for("/private/child.xml") + seed.hits_for("/private/index.xml"),
        0
    );
    assert_eq!(foreign.hit_count(), 0);
}

#[tokio::test]
async fn traversal_checks_final_child_urls_and_bounds_leaf_inventory() {
    let foreign =
        MockHttpServer::spawn(|_| resp("200 OK", "text/html", b"<main>Foreign content</main>"))
            .await;
    let foreign_url = foreign.url("/docs/landing");
    let server = MockHttpServer::spawn(move |req| {
        let base = &req.base_url;
        let html = |body: &str| resp("200 OK", "text/html", body.as_bytes());
        match req.path.as_str() {
            "/docs/" => html("<main><a href='/docs/child-origin'>Origin</a><a href='/docs/child-path'>Path</a><a href='/docs/child-leaf'>Leaf</a><a href='/docs/child-static'>Static</a></main>"),
            "/docs/child-origin" => http_redirect("302 Found", &foreign_url),
            "/docs/child-path" => http_redirect("302 Found", "/outside"),
            "/docs/child-leaf" => http_redirect("302 Found", "/docs/report.pdf"),
            "/docs/child-static" => http_redirect("302 Found", "/docs/logo.png"),
            "/outside" | "/docs/report.pdf" | "/docs/logo.png" => html("<main>Redirected evidence</main>"),
            "/leaves" => html(&format!(
                "<main>{}</main>",
                (0..160).map(|i| format!("<a href='/leaf-{i}.pdf?query={}'>PDF {i}</a>", "x".repeat(800))).collect::<String>()
            )),
            "/seed" => html("<main><a href='/guide'>Guide</a></main>"),
            "/linkless" => html("<main>Linkless seed evidence</main>"),
            "/guide" => html("<main><a href='/api'>API</a></main>"),
            "/api" => html("<main>Endpoint evidence</main>"),
            "/sitemap.xml" => resp(
                "200 OK",
                "application/xml",
                format!(
                    "<urlset><url><loc>{base}/linkless</loc></url><url><loc>{base}/guide#top</loc></url>{}</urlset>",
                    (0..250).map(|i| format!("<url><loc>{base}/docs/{i}#section</loc></url>")).collect::<String>()
                )
                .as_bytes(),
            ),
            _ => resp("404 Not Found", "text/plain", b"missing"),
        }
    })
    .await;
    let base = server.base_url();
    let dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        ..test_runtime_config(dir.path())
    })
    .unwrap();

    for _ in 0..2 {
        let result = crawl(
            &ctx,
            &server.url("/docs/"),
            CrawlOptions {
                respect_robots: false,
                path_filter: Some("/docs/".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.pages.len(), 1);
        assert!(result.failed_pages.is_empty());
        assert_eq!(result.document_leaves.len(), 1);
        assert_eq!(
            result.document_leaves[0].url,
            server.url("/docs/report.pdf")
        );
    }

    let result = crawl(
        &ctx,
        &server.url("/leaves"),
        CrawlOptions {
            max_depth: 0,
            max_discovered_urls: Some(130),
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.document_leaves.len(), 130);
    assert_eq!(result.omitted_document_leaves, 30);
    let report = pleb::crawl::format_crawl_output(&result, "localhost");
    assert!(report.len() <= 100_000);
    assert!(report.contains("30 document leaves omitted at discovery"));

    let filtered = map(
        &ctx,
        &server.url("/seed#start"),
        MapOptions {
            limit: 100,
            path_filter: Some("/docs/".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(filtered.pages_attempted, 1);
    assert_eq!(filtered.urls.len(), 100);
    assert!(filtered
        .urls
        .iter()
        .all(|u| u.starts_with(&format!("{base}/docs/")) && !u.contains('#')));
    assert_eq!(filtered.sitemap_total_matching, Some(250));
    assert!(pleb::crawl::format_map_output(&filtered, "localhost").contains("100 of 250"));

    assert!(map(
        &ctx,
        &server.url("/seed"),
        MapOptions {
            use_sitemap: false,
            ..Default::default()
        }
    )
    .await
    .unwrap()
    .urls
    .contains(&server.url("/api")));
    let mapped = map(
        &ctx,
        &server.url("/seed"),
        MapOptions {
            limit: 500,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(mapped.pages_attempted, 1);
    assert!(mapped.urls.contains(&server.url("/guide")));
    let limited = map(
        &ctx,
        &server.url("/linkless"),
        MapOptions {
            limit: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        limited.urls,
        [server.url("/guide"), server.url("/linkless")]
    );
    let leaves = map(
        &ctx,
        &server.url("/leaves"),
        MapOptions {
            limit: 3,
            use_sitemap: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(leaves.document_leaves.len(), 3);
    assert_eq!(leaves.omitted_document_leaves, 157);
}

const PROJECTION_HTML: &str = "<!doctype html><html><body><main><h1>Guide</h1><h2>Setup</h2><p>Install the client.</p><img width='900' height='450' src='/arch.png' alt='Architecture diagram'><p><a href='/manual.pdf'>Download the manual</a></p><h2>PrivateHeading</h2><p>Other information.</p></main></body></html>";
const PROJECTION_MIRROR: &str = "# Guide\n\n## Setup\n\nInstall from the accepted mirror.";

async fn spawn_projection_server() -> (MockHttpServer, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let total = Arc::new(AtomicUsize::new(0));
    let assets = Arc::new(AtomicUsize::new(0));
    let conditional = Arc::new(AtomicUsize::new(0));
    let (total_s, assets_s, cond_s) = (
        Arc::clone(&total),
        Arc::clone(&assets),
        Arc::clone(&conditional),
    );
    let server = MockHttpServer::spawn(move |req| {
        let hit = total_s.fetch_add(1, Ordering::SeqCst) + 1;
        let revalidate = req.header("if-none-match").is_some();
        match req.route() {
            "/stale" | "/stale-controls" if revalidate => {
                cond_s.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "304 Not Modified",
                    "",
                    &[("ETag", "\"digest-v1\""), ("Cache-Control", "public, max-age=120")],
                    b"",
                )
            }
            "/controls" | "/stale-controls" => {
                let cc = if req.path == "/controls" { "max-age=120" } else { "no-cache" };
                http_response(
                    "200 OK",
                    "text/html",
                    &[("Cache-Control", cc), ("ETag", "\"digest-v1\"")],
                    b"<main><button aria-expanded=false aria-controls=details>Details</button><div id=details hidden>Hidden panel text</div></main>",
                )
            }
            "/learn" if hit == 1 => resp("200 OK", "text/html", br#"<div id="root"></div><noscript>Please enable JavaScript</noscript>"#),
            "/alternate" | "/learn" => http_response(
                "200 OK",
                "text/html",
                &[("Cache-Control", "public, max-age=120")],
                br#"<link rel="alternate" type="text/markdown" href="/mirror.md"><main>Literal pricing details</main>"#,
            ),
            "/document" | "/stale" | "/with-mirror" => {
                let hdrs: &[(&str, &str)] = match req.route() {
                    "/stale" => &[("Cache-Control", "no-cache"), ("ETag", "\"digest-v1\"")],
                    "/with-mirror" => &[
                        ("Cache-Control", "public, max-age=120"),
                        ("Link", r#"</mirror.md>; rel="alternate"; type="text/markdown""#),
                    ],
                    _ => &[("Cache-Control", "public, max-age=120")],
                };
                http_response("200 OK", "text/html", hdrs, PROJECTION_HTML.as_bytes())
            }
            "/mirror.md" => resp("200 OK", "text/markdown", PROJECTION_MIRROR.as_bytes()),
            "/digest.pdf" => resp("200 OK", "application/pdf", b"%PDF-1.7\n"),
            "/openapi.json" => resp(
                "200 OK",
                "application/json",
                br#"{"openapi":"3.1.0","paths":{"/visible":{"get":{"summary":"Keep this operation"}},"/PrivateJsonKey":{"get":{}}}}"#,
            ),
            "/arch.png" | "/manual.pdf" => {
                assets_s.fetch_add(1, Ordering::SeqCst);
                resp("404 Not Found", "text/plain", b"asset unexpectedly fetched")
            }
            _ => resp("404 Not Found", "text/plain", b"not found"),
        }
    })
    .await;
    (server, assets, conditional)
}

#[cfg(unix)]
#[tokio::test]
async fn organic_cef_learning_respects_discovery_evidence_on_miss() {
    use pleb::policy::{
        page_cache::{now_unix_secs, AcceptClass},
        PageCacheKey, PageCacheLookup,
    };
    for source in [SourceMode::Literal, SourceMode::Auto] {
        let state = TempStateDir::new();
        let renderer = mock_renderer_context(&state, true);
        let ctx = RuntimeContext::new(RuntimeConfig {
            allow_local_page_cache_for_tests: true,
            use_daemon: false,
            ..renderer.config.clone()
        })
        .unwrap();
        let (server, ..) = spawn_projection_server().await;
        let url = format!("{}/learn", server.localhost_url());
        let parsed = url.parse().unwrap();
        let key = SiteCache::key(&parsed);
        let html = PageCacheKey::build(&parsed, AcceptClass::Html).key_hex();
        let first = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                source,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(first.strategy, "cef");
        let hint = ctx.site_cache.get(&key).unwrap();
        assert_eq!(hint.strategy, "cef");
        let required = source == SourceMode::Auto;
        assert_eq!(hint.cef_required_for.as_ref(), required.then_some(&html));
        assert!(matches!(
            ctx.page_cache.lookup(&html, now_unix_secs()),
            PageCacheLookup::Miss
        ));
        if required {
            assert_eq!(
                fetch_document(&ctx, &url, &FetchOptions::default())
                    .await
                    .unwrap()
                    .strategy,
                "cef"
            );
            assert_eq!(server.hit_count(), 1);
        }
        let page = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                no_cache: required,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(page.strategy, "markdown_mirror");
        assert!(page.content.contains("accepted mirror"));
        let after = ctx.site_cache.get(&key);
        assert_eq!(after.is_some(), required);
        if let Some(after) = after {
            assert_eq!(after.cef_required_for, hint.cef_required_for);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn auto_rediscovers_html_alternate_after_literal_and_learned_cef() {
    let (server, ..) = spawn_projection_server().await;
    let url = format!("{}/alternate", server.localhost_url());
    let state = TempStateDir::new();
    let renderer = challenge_renderer_context(&state);
    let ctx = RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        use_daemon: false,
        ..renderer.config.clone()
    })
    .unwrap();
    assert!(ctx.cef.is_available());
    let key = SiteCache::key(&url.parse().unwrap());
    for (offset, no_cache) in [(0, false), (10, false), (0, true)] {
        let literal = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                source: SourceMode::Literal,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(literal.content.contains("Literal pricing"));
        ctx.site_cache.record(&key, "cef");
        let page = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                extract: ExtractOptions {
                    offset,
                    ..Default::default()
                },
                no_cache,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(page.strategy, "markdown_mirror");
        assert!(page.content.contains("accepted mirror"));
        assert_eq!(ctx.site_cache.get(&key).is_some(), no_cache);
        assert!(!state.join("spawned").exists());
    }
}

fn projection_context(state: &TempStateDir) -> RuntimeContext {
    RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        pdf_worker_executable: Some(state.join("missing-pdf-worker")),
        ..test_runtime_config(state.path())
    })
    .unwrap()
}

#[tokio::test]
async fn wave14_filtered_resources_precede_manifest_cues_and_explicit_staging() {
    use pleb::arguments::Surface;
    use pleb::extract::ResourceKind;
    let (server, assets, _) = spawn_projection_server().await;
    let state = TempStateDir::new();
    let ctx = projection_context(&state);
    let url = format!("{}/document", server.localhost_url());
    let options = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Literal,
        ..Default::default()
    };
    let all = fetch_document(&ctx, &url, &options).await.unwrap();
    let expected = all
        .resources
        .iter()
        .find(|r| r.kind == ResourceKind::Document)
        .unwrap();
    let discarded = all
        .resources
        .iter()
        .find(|r| r.kind == ResourceKind::Diagram)
        .unwrap();
    for resources in [ResourcePolicy::None, ResourcePolicy::Manifest] {
        let options = FetchOptions {
            extract: ExtractOptions {
                resource_kinds: vec![ResourceKind::Document],
                ..Default::default()
            },
            resources,
            ..options.clone()
        };
        let filtered = fetch_document(&ctx, &url, &options).await.unwrap();
        assert_eq!(filtered.resources.len(), 1);
        assert_eq!(filtered.resources[0].identifier, expected.identifier);
        assert!(filtered.content.contains("![Architecture diagram]"));
        assert!(!filtered.content.contains(&discarded.identifier));
        assert_eq!(
            filtered.content.contains(&expected.identifier),
            resources == ResourcePolicy::Manifest
        );
        let cue = pleb::fetch::format_resource_cue(&filtered.resources, Surface::CliFetch)
            .unwrap_or_default();
        assert!(!cue.contains(&discarded.identifier));
        assert_eq!(assets.load(Ordering::SeqCst), 0);
        let staged = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                stage_resources: vec![discarded.identifier.clone(), discarded.url.clone()],
                ..options
            },
        )
        .await
        .unwrap();
        let warning = staged.warning.unwrap();
        assert!(warning.contains(&discarded.identifier) && warning.contains(&discarded.url));
        assert_eq!(assets.load(Ordering::SeqCst), 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn authenticated_focus_miss_keeps_query_out_of_stderr_and_json() {
    let (server, ..) = spawn_projection_server().await;
    let state = TempStateDir::new();
    let storage = state.write_private_file(
        "storage.json",
        br#"{"cookies":[{"name":"sid","value":"fixture","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
    );
    let query = "confidentialidentifier";
    for json in [false, true] {
        let mut cmd = PlebCmd::new(state.path())
            .args([
                "fetch",
                "--no-daemon",
                "--render",
                "cronet",
                "--source",
                "literal",
                "--focus",
                query,
                "--cookie-domain",
                "localhost",
                "--storage-state",
            ])
            .arg(&storage)
            .arg(format!("{}/document", server.localhost_url()));
        if json {
            cmd = cmd.arg("--json");
        }
        let output = cmd.output_async().await;
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains(query));
        let warning = if json {
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            result["warning"].as_str().unwrap().to_owned()
        } else {
            stderr
        };
        assert!(
            warning.contains("matched no sections") && !warning.contains(query),
            "{warning}"
        );
    }
}

#[tokio::test]
async fn wave14_authenticated_hit_then_miss_uses_only_fixed_advisory() {
    use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
    use pleb::fetch::FetchMetadataOutput;
    let (server, ..) = spawn_projection_server().await;
    let base = server.localhost_url();
    let state = TempStateDir::new();
    let jar = PinnedCookieJar::from_json_bytes(
        br#"{"cookies":[{"name":"sid","value":"fixture","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
        CookieDomainPin::parse("localhost").unwrap(),
    )
    .unwrap();
    let ctx =
        pleb::context::AuthenticatedContext::new(test_runtime_config(state.path()), jar, None);
    let advisory = "requested section was not found in authenticated document";
    for (route, selector, included, excluded) in [
        (
            "/document",
            "Setup",
            "Install the client.",
            "PrivateHeading",
        ),
        (
            "/openapi.json",
            "GET /visible",
            "Keep this operation",
            "PrivateJsonKey",
        ),
    ] {
        for max_bytes in [None, Some(1)] {
            let result = fetch_document(
                &ctx,
                &format!("{base}{route}"),
                &FetchOptions {
                    render: RenderMode::Cronet,
                    source: SourceMode::Literal,
                    extract: ExtractOptions {
                        sections: vec![selector.into(), "Missing".into()],
                        max_bytes,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(result.sections[0].matched);
            assert!(!result.sections[1].matched && !result.sections[1].truncated);
            assert_eq!(result.sections[1].warning.as_deref(), Some(advisory));
            let metadata = serde_json::to_value(FetchMetadataOutput::from(&result)).unwrap();
            assert!(metadata.get("content").is_none());
            assert_eq!(metadata["sections"][1]["warning"], advisory);
            assert_eq!(metadata["content_bytes"], result.content.len());
            assert!(!metadata.to_string().contains(excluded));
            assert!(!result.content.contains(excluded));
            if max_bytes.is_none() {
                assert!(result.content.contains(included));
            } else {
                assert!(result.content.len() <= 1);
            }
        }
    }
    let mismatch = fetch_document(
        &ctx,
        &format!("{base}/document?private=secret"),
        &FetchOptions {
            render: RenderMode::Cronet,
            source: SourceMode::Literal,
            expected_sha256: Some("0".repeat(64).parse().unwrap()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(mismatch.kind(), "digest_mismatch");
    assert!(!mismatch.to_string().contains("private=secret"));
    assert!(!mismatch.to_string().contains("PrivateHeading"));
}

#[tokio::test]
async fn static_reveal_digest_mismatch_neither_admits_nor_renews() {
    let (server, _, conditional) = spawn_projection_server().await;
    let base = server.localhost_url();
    let state = TempStateDir::new();
    let ctx = projection_context(&state);
    let mut options = FetchOptions {
        respect_robots: false,
        extract: ExtractOptions {
            reveal: RevealPolicy::Disclosures,
            ..Default::default()
        },
        ..Default::default()
    };
    let wrong = Some("0".repeat(64).parse().unwrap());
    options.expected_sha256 = wrong.clone();
    assert!(matches!(
        fetch_document(&ctx, &format!("{base}/controls"), &options).await,
        Err(FetchError::DigestMismatch { .. })
    ));
    assert_eq!(
        pleb::policy::page_cache::page_cache_stats(state.path()).entries,
        0
    );
    let url = format!("{base}/stale-controls");
    options.expected_sha256 = None;
    assert!(fetch_document(&ctx, &url, &options)
        .await
        .unwrap()
        .content
        .contains("Hidden panel text"));
    options.expected_sha256 = wrong;
    assert!(matches!(
        fetch_document(&ctx, &url, &options).await,
        Err(FetchError::DigestMismatch { .. })
    ));
    let before = conditional.load(Ordering::SeqCst);
    options.expected_sha256 = None;
    fetch_document(&ctx, &url, &options).await.unwrap();
    assert_eq!(conditional.load(Ordering::SeqCst), before + 1);
}

#[tokio::test]
async fn wave14_digest_guards_enrichment_cache_mirror_and_pdf_worker() {
    use pleb::policy::page_cache::page_cache_stats;
    let (server, assets, conditional) = spawn_projection_server().await;
    let base = server.localhost_url();
    let state = TempStateDir::new();
    let ctx = projection_context(&state);
    let selected = |value: String| FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Auto,
        expected_sha256: Some(value.parse().unwrap()),
        ..Default::default()
    };
    let digest = sha256_hex(PROJECTION_HTML.as_bytes());
    let wrong = "0".repeat(64);
    assert!("é"
        .repeat(32)
        .parse::<pleb::arguments::Sha256Digest>()
        .is_err());
    let mut mismatch = selected(wrong.clone());
    mismatch.resources = ResourcePolicy::All;
    mismatch.stage_resources = vec![format!("{base}/arch.png")];
    let error = fetch_document(&ctx, &format!("{base}/document"), &mismatch)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "digest_mismatch");
    assert_eq!(error.exit_code(), 8);
    assert!(
        matches!(error, FetchError::DigestMismatch { expected, actual } if expected == wrong && actual == digest)
    );
    assert_eq!(server.hit_count(), 1);
    assert_eq!(assets.load(Ordering::SeqCst), 0);
    assert_eq!(page_cache_stats(state.path()).entries, 0);

    let document_url = format!("{base}/document");
    let ok = fetch_document(&ctx, &document_url, &selected(digest.to_ascii_uppercase()))
        .await
        .unwrap();
    assert_eq!(ok.acquired_sha256, digest);
    let total_after_http = server.hit_count();
    assert_eq!(
        fetch_document(&ctx, &document_url, &mismatch)
            .await
            .unwrap_err()
            .kind(),
        "digest_mismatch"
    );
    assert_eq!(server.hit_count(), total_after_http);
    assert_eq!(page_cache_stats(state.path()).entries, 1);

    let stale = format!("{base}/stale");
    fetch_document(&ctx, &stale, &selected(digest.clone()))
        .await
        .unwrap();
    assert_eq!(
        fetch_document(&ctx, &stale, &mismatch)
            .await
            .unwrap_err()
            .kind(),
        "digest_mismatch"
    );
    assert_eq!(conditional.load(Ordering::SeqCst), 1);
    assert!(
        fetch_document(&ctx, &stale, &selected(digest.clone()))
            .await
            .unwrap()
            .cached
    );
    assert_eq!(
        conditional.load(Ordering::SeqCst),
        2,
        "a mismatch must leave the record stale"
    );

    let mirror = format!("{base}/with-mirror");
    let error = fetch_document(&ctx, &mirror, &selected(digest))
        .await
        .unwrap_err();
    let mirror_digest = sha256_hex(PROJECTION_MIRROR.as_bytes());
    assert!(matches!(error, FetchError::DigestMismatch { actual, .. } if actual == mirror_digest));
    assert_eq!(page_cache_stats(state.path()).entries, 2);
    let result = fetch_document(&ctx, &mirror, &selected(mirror_digest.clone()))
        .await
        .unwrap();
    assert_eq!(result.strategy, "markdown_mirror");
    assert_eq!(result.acquired_sha256, mirror_digest);

    let pdf = format!("{base}/digest.pdf");
    assert_eq!(
        fetch_document(&ctx, &pdf, &mismatch)
            .await
            .unwrap_err()
            .kind(),
        "digest_mismatch"
    );
    assert_eq!(
        fetch_document(&ctx, &pdf, &selected(sha256_hex(b"%PDF-1.7\n")))
            .await
            .unwrap_err()
            .kind(),
        "unsupported_content_type",
        "matching bytes proceed to the deliberately unavailable worker",
    );
    assert_eq!(assets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn digest_checks_follow_cache_revocation_and_replacement_policy() {
    use pleb::policy::page_cache::page_cache_stats;
    const OLD: &str = "# Original document\n\nOriginal body.";
    const NEW: &str = "# Updated document\n\nReplacement body.";
    const PDF: &str = "%PDF-1.7\n";

    let conditional_count = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));
    let (cond_srv, revoked_srv) = (Arc::clone(&conditional_count), Arc::clone(&revoked));
    let server = MockHttpServer::spawn(move |req| {
        let conditional = req.header("if-none-match").is_some();
        if conditional {
            cond_srv.fetch_add(1, Ordering::SeqCst);
        }
        let (status, cc, body) = match (req.path.as_str(), conditional) {
            ("/revoked", true) => {
                revoked_srv.store(true, Ordering::SeqCst);
                ("304 Not Modified", "no-store", "")
            }
            ("/revoked", false) if revoked_srv.load(Ordering::SeqCst) => {
                ("200 OK", "no-store", NEW)
            }
            ("/replacement", true) => ("200 OK", "no-store", NEW),
            ("/pdf-replacement", true) => ("200 OK", "no-store", PDF),
            ("/cacheable", true) => ("200 OK", "max-age=3600", NEW),
            (_, false) => ("200 OK", "no-cache", OLD),
            _ => panic!("unexpected request for {}", req.path),
        };
        let ct = if req.path == "/pdf-replacement" && conditional {
            "application/pdf"
        } else {
            "text/markdown"
        };
        let hdrs: Vec<(&str, &str)> = if !conditional && status == "200 OK" && cc == "no-cache" {
            vec![("Cache-Control", cc), ("ETag", "\"old\"")]
        } else {
            vec![("Cache-Control", cc)]
        };
        http_response(status, ct, &hdrs, body.as_bytes())
    })
    .await;

    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        ..test_runtime_config(state.path())
    })
    .unwrap();
    let old = FetchOptions {
        render: RenderMode::Cronet,
        respect_robots: false,
        expected_sha256: Some(sha256_hex(OLD.as_bytes()).parse().unwrap()),
        ..Default::default()
    };
    let new = FetchOptions {
        expected_sha256: Some(sha256_hex(NEW.as_bytes()).parse().unwrap()),
        ..old.clone()
    };

    let revoked_url = server.url("/revoked");
    fetch_document(&ctx, &revoked_url, &old).await.unwrap();
    assert_eq!(page_cache_stats(state.path()).entries, 1);
    let output = fetch_document(&ctx, &revoked_url, &new).await.unwrap();
    assert!(!output.cached);
    assert_eq!(
        output.acquired_sha256,
        new.expected_sha256.as_deref().unwrap()
    );
    assert_eq!(page_cache_stats(state.path()).entries, 0);

    for (path, replacement, remaining_entries) in [
        ("replacement", NEW, 0),
        ("pdf-replacement", PDF, 0),
        ("cacheable", NEW, 1),
    ] {
        let url = server.url(&format!("/{path}"));
        fetch_document(&ctx, &url, &old).await.unwrap();
        assert_eq!(page_cache_stats(state.path()).entries, 1);
        assert!(matches!(
            fetch_document(&ctx, &url, &old).await,
            Err(FetchError::DigestMismatch { actual, .. }) if actual == sha256_hex(replacement.as_bytes())
        ));
        assert_eq!(page_cache_stats(state.path()).entries, remaining_entries);
    }
    assert!(
        !fetch_document(&ctx, &server.url("/cacheable"), &new)
            .await
            .unwrap()
            .cached
    );
    assert_eq!(conditional_count.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn explicit_proxy_routes_through_proxy_and_fails_closed_when_unreachable() {
    let origin = MockHttpServer::spawn(|_| resp("200 OK", "text/plain", b"direct-origin")).await;
    let proxy =
        MockHttpServer::spawn(|_| resp("200 OK", "text/plain", b"via-loopback-proxy")).await;
    let closed_port = unused_loopback_addr().await.port();
    let storage = TempStateDir::new();
    let target_url = origin.url("/proxied");
    let closed_proxy = format!("http://127.0.0.1:{closed_port}");

    let client = pleb::transport::TransportClient::new_direct(
        storage.path(),
        Some(proxy.base_url()),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        client.get(&target_url).await.unwrap().text(),
        "via-loopback-proxy"
    );
    assert_eq!(proxy.hit_count(), 1);
    assert_eq!(origin.hit_count(), 0);

    let fail_direct = pleb::transport::TransportClient::new_direct(
        storage.path(),
        Some(&closed_proxy),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(fail_direct.get(&target_url).await.is_err());
    let fail_ephemeral = pleb::transport::TransportClient::new_ephemeral_direct(
        Some(&closed_proxy),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(fail_ephemeral.get(&target_url).await.is_err());
    assert_eq!(origin.hit_count(), 0);
}

#[tokio::test]
async fn map_blocks_cross_port_and_userinfo_sitemap_ssrf_and_redirects() {
    let victim =
        MockHttpServer::spawn(|_| resp("200 OK", "application/xml", b"<urlset></urlset>      "))
            .await;
    let victim_origin = victim.base_url().to_string();
    let origin = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => resp(
            "200 OK",
            "text/plain",
            format!(
                "User-agent: *\nAllow: /\nSitemap: {victim_origin}/from-robots.xml\nSitemap: http://user:pass@127.0.0.1:{}/userinfo.xml\n",
                req.port
            )
            .as_bytes(),
        ),
        "/sitemap.xml" => resp(
            "200 OK",
            "application/xml",
            format!(
                "<sitemapindex><sitemap><loc>{victim_origin}/from-index.xml</loc></sitemap><sitemap><loc>{}/redir-sm.xml</loc></sitemap><sitemap><loc>{}/valid-sm.xml</loc></sitemap></sitemapindex>",
                req.base_url, req.base_url
            )
            .as_bytes(),
        ),
        "/redir-sm.xml" => http_redirect("302 Found", &format!("{victim_origin}/from-redirect.xml")),
        "/valid-sm.xml" => resp("200 OK", "application/xml", format!("<urlset><url><loc>{}/ok-page</loc></url></urlset>", req.base_url).as_bytes()),
        _ => resp("200 OK", "text/html", b"<html><body><h1>Seed</h1></body></html>"),
    })
    .await;
    let state = TempStateDir::new();
    let ctx = test_context(&state);
    let out = map(
        &ctx,
        &origin.url("/"),
        MapOptions {
            use_sitemap: true,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(victim.hit_count(), 0);
    assert!(
        out.urls.iter().any(|u| u.ends_with("/ok-page")),
        "valid same-origin sitemap entry should still be discovered: {:?}",
        out.urls
    );
}

#[tokio::test]
async fn fetch_raw_and_staged_asset_enforce_post_redirect_robots_and_challenge_classification() {
    let server = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/robots.txt" => resp(
            "200 OK",
            "text/plain",
            b"User-agent: *\nDisallow: /disallowed\n",
        ),
        "/redir-to-disallowed" => {
            http_redirect("302 Found", &format!("{}/disallowed", req.base_url))
        }
        "/disallowed" => resp("200 OK", "text/plain", b"secret raw asset"),
        "/cf-challenge" => http_response(
            "403 Forbidden",
            "text/html",
            &[("cf-mitigated", "challenge")],
            b"<html><title>Just a moment...</title><body>Checking your browser</body></html>",
        ),
        _ => resp("404 Not Found", "", b""),
    })
    .await;
    let state = TempStateDir::new();
    let ctx = test_context(&state);

    let raw_robots = fetch_raw(&ctx, &server.url("/redir-to-disallowed"), true)
        .await
        .unwrap_err();
    assert!(
        matches!(raw_robots, FetchError::RobotsDisallowed { .. }),
        "expected RobotsDisallowed, got {raw_robots:?}"
    );
    let staged_robots = fetch_staged_asset(&ctx, &server.url("/redir-to-disallowed"), None, true)
        .await
        .unwrap_err();
    assert!(
        matches!(staged_robots, FetchError::RobotsDisallowed { .. }),
        "expected RobotsDisallowed, got {staged_robots:?}"
    );

    let raw_challenge = fetch_raw(&ctx, &server.url("/cf-challenge"), false)
        .await
        .unwrap_err();
    assert!(
        matches!(raw_challenge, FetchError::Challenge { status: 403, .. }),
        "expected Challenge, got {raw_challenge:?}"
    );
    assert_eq!(raw_challenge.exit_code(), 2);

    let staged_challenge = fetch_staged_asset(&ctx, &server.url("/cf-challenge"), None, false)
        .await
        .unwrap_err();
    assert!(
        matches!(staged_challenge, FetchError::Challenge { status: 403, .. }),
        "expected Challenge, got {staged_challenge:?}"
    );
    assert_eq!(staged_challenge.exit_code(), 2);
}

#[tokio::test]
async fn wave2_discourse_raw_mirror_and_env_proxy_routing_cache_and_public_only_custody() {
    // 1. Discourse `<meta name="generator">` loopback fetch negotiates `/raw/<id>` mirror end-to-end.
    let disc = MockHttpServer::spawn(|req| {
        if req.path == "/raw/12345" {
            resp(
                "200 OK",
                "text/plain; charset=utf-8",
                b"alice | 2026-12-14 00:00:00 UTC | #1\n\nDiscourse raw mirror body DISCOURSE_RAW_TEST_882.",
            )
        } else {
            http_html(concat!(
                "<!doctype html><html><head><meta charset=\"utf-8\">",
                "<meta name=\"generator\" content=\"Discourse 3.4.0 - https://github.com/discourse/discourse\">",
                "<title>Topic Slug</title></head><body><main><h1>Topic Slug</h1>",
                "<p>HTML fallback topic body with enough prose to pass classification without shell warnings.</p>",
                "</main></body></html>"
            ))
        }
    })
    .await;
    let disc_state = TempStateDir::new();
    let disc_ctx = test_context(&disc_state);
    let topic_url = disc.url("/t/topic-slug/12345");
    let disc_out = fetch_document(&disc_ctx, &topic_url, &cronet_opts())
        .await
        .unwrap();
    assert_eq!(disc_out.strategy, "markdown_mirror");
    assert_eq!(
        disc_out.representation_url.as_deref(),
        Some(disc.url("/raw/12345").as_str())
    );
    assert!(disc_out.content.contains("DISCOURSE_RAW_TEST_882"));

    let disc_lit = fetch_document(
        &disc_ctx,
        &topic_url,
        &FetchOptions {
            render: RenderMode::Cronet,
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_ne!(disc_lit.strategy, "markdown_mirror");
    assert!(disc_lit.content.contains("HTML fallback topic body"));

    // 2. `--proxy env` loopback routing, bypass, header stripping, cache bypass, and public_only fail-closed.
    let direct = MockHttpServer::spawn(|_| {
        http_response(
            "200 OK",
            "text/html; charset=utf-8",
            &[("Cache-Control", "public, max-age=3600")],
            b"<html><head><title>Direct Target</title></head><body><main><h1>Direct Target</h1><p>Served directly via bypass rule.</p></main></body></html>",
        )
    })
    .await;
    let direct_port = direct.port();
    let proxy = MockHttpServer::spawn(move |req| {
        if req.path.contains("/redir-to-direct") {
            http_redirect("302 Found", &format!("http://127.0.0.1:{direct_port}/landed"))
        } else {
            http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Cache-Control", "public, max-age=3600")],
                b"<html><head><title>Proxied Target</title></head><body><main><h1>Proxied Target</h1><p>Served through env proxy.</p></main></body></html>",
            )
        }
    })
    .await;

    let env_state = TempStateDir::new();
    let policy = ProxyPolicy::from_env_vars(
        Some(&format!("http://proxyuser:proxypass@{}", proxy.addr())),
        None,
        Some(&format!(
            "127.0.0.1:{direct_port}, *.bypass.internal, 10.0.0.0/8, [::1]:9999"
        )),
    );
    assert!(policy
        .for_url(&url::Url::parse("http://sub.bypass.internal/a").unwrap())
        .is_none());
    assert!(policy
        .for_url(&url::Url::parse("http://10.1.2.3/a").unwrap())
        .is_none());
    assert!(policy
        .for_url(&url::Url::parse("http://[::1]:9999/a").unwrap())
        .is_none());

    let env_ctx = RuntimeContext::new(RuntimeConfig {
        proxy: policy,
        ..test_runtime_config(env_state.path())
    })
    .unwrap();

    let proxied_1 = fetch_document(
        &env_ctx,
        "http://127.0.0.1:65430/via-proxy",
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert!(proxied_1.content.contains("Served through env proxy."));
    assert!(!proxied_1.cached);
    let proxied_2 = fetch_document(
        &env_ctx,
        "http://127.0.0.1:65430/via-proxy",
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        !proxied_2.cached,
        "ProxyPolicy::Env must never replay page-cache"
    );
    assert_eq!(proxy.hit_count(), 2);

    let bypassed = fetch_document(&env_ctx, &direct.url("/direct"), &FetchOptions::default())
        .await
        .unwrap();
    assert!(bypassed
        .content
        .contains("Served directly via bypass rule."));
    assert_eq!(direct.hit_count(), 1);

    let hopped = fetch_document(
        &env_ctx,
        "http://127.0.0.1:65430/redir-to-direct",
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert!(hopped.content.contains("Served directly via bypass rule."));
    assert_eq!(proxy.hit_count(), 3);
    assert_eq!(direct.hit_count(), 2);

    for req in proxy.recorded() {
        assert!(
            req.header("proxy-authorization")
                .is_some_and(|v| v.to_ascii_lowercase().starts_with("basic ")),
            "proxy hop expected Proxy-Authorization: {}",
            req.raw
        );
    }
    for req in direct.recorded() {
        assert!(
            req.header("proxy-authorization").is_none(),
            "direct server must never receive Proxy-Authorization: {}",
            req.raw
        );
    }

    let pub_err = fetch_document(
        &env_ctx,
        "https://example.com/",
        &FetchOptions {
            public_only: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            pub_err,
            FetchError::InvalidInput(_) | FetchError::Transport(_)
        ),
        "expected fail-closed public_only error under ProxyPolicy::Env, got {pub_err:?}"
    );
}

#[tokio::test]
async fn limited_map_uses_article_labels_before_cutting_the_inventory() {
    let server = spawn_mock_server().await;
    let state = TempStateDir::new();
    let ctx = projection_context(&state);
    for use_sitemap in [false, true] {
        for (focus, want) in [
            (None, "C"),
            (Some("Message format v2.9"), "B"),
            (Some("Index"), "A"),
        ] {
            let result = map(
                &ctx,
                &server.url("/inventory/index"),
                MapOptions {
                    limit: 1,
                    max_attempts: 1,
                    path_filter: Some("/ref/".into()),
                    use_sitemap,
                    focus: focus.map(str::to_owned),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(
                result.urls,
                [server.url(&format!("/ref/{want}"))],
                "{use_sitemap} {focus:?}"
            );
            assert_eq!(result.from_sitemap, usize::from(use_sitemap));
            assert_eq!(result.pages_attempted, 1);
        }
    }
}

#[tokio::test]
async fn w1b_precedence_matrix_cache_learned_hint_explicit_rule_literal_and_no_cache() {
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let html_hits = Arc::new(AtomicUsize::new(0));
    let mirror_hits = Arc::new(AtomicUsize::new(0));
    let (html_c, mirror_c) = (Arc::clone(&html_hits), Arc::clone(&mirror_hits));
    let server = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/doc" => {
            html_c.fetch_add(1, Ordering::SeqCst);
            http_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[
                    ("Cache-Control", "public, max-age=300"),
                    ("Link", r#"</doc.md>; rel="alternate"; type="text/markdown""#),
                ],
                b"<html><head><title>Doc HTML</title></head><body><main><h1>Doc HTML</h1><p>Literal HTML representation body.</p></main></body></html>",
            )
        }
        "/doc.md" => {
            mirror_c.fetch_add(1, Ordering::SeqCst);
            http_response(
                "200 OK",
                "text/markdown; charset=utf-8",
                &[("Cache-Control", "public, max-age=300")],
                b"# Doc Mirror\n\nMarkdown mirror representation body.\n",
            )
        }
        _ => resp("404 Not Found", "", b""),
    })
    .await;
    let doc_url = server.url("/doc");
    let cdp = MockCdpServer::builder(
        "<html><head><title>CDP Rendered</title></head><body><main><h1>CDP Rendered</h1><p>Rendered via CDP browser.</p></main></body></html>",
    )
    .unknown_method_empty()
    .start()
    .await;

    // Pair A: fresh compatible mirror beats learned site_cache browser hint.
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        cdp_url: Some(cdp.ws_url()),
        prefer_cdp: true,
        allow_local_page_cache_for_tests: true,
        ..test_runtime_config(state.path())
    })
    .unwrap();
    let auto_opts = FetchOptions {
        render: RenderMode::Auto,
        source: SourceMode::Auto,
        respect_robots: false,
        ..Default::default()
    };

    let seeded = fetch_document(&ctx, &doc_url, &auto_opts).await.unwrap();
    assert!(!seeded.cached);
    assert_eq!(seeded.strategy, "markdown_mirror");
    assert!(seeded.content.contains("Markdown mirror representation"));
    assert_eq!(html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1);

    let site_key = SiteCache::key(&url::Url::parse(&doc_url).unwrap());
    ctx.site_cache.record(&site_key, "cdp");

    let fresh_hit = fetch_document(&ctx, &doc_url, &auto_opts).await.unwrap();
    assert!(fresh_hit.cached);
    assert_eq!(fresh_hit.strategy, "markdown_mirror");
    assert_eq!(cdp.navigate_hits(), 0);
    assert_eq!(html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1);

    let literal_res = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            source: SourceMode::Literal,
            ..auto_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(!literal_res.cached);
    assert_eq!(literal_res.strategy, "cdp");
    assert!(literal_res.content.contains("Rendered via CDP browser."));
    assert_eq!(cdp.navigate_hits(), 1);

    let no_cache_res = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            no_cache: true,
            ..auto_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(!no_cache_res.cached);
    assert_eq!(no_cache_res.strategy, "cdp");
    assert_eq!(cdp.navigate_hits(), 2);
    assert_eq!(
        ctx.site_cache.get(&site_key).map(|e| e.strategy),
        Some("cdp".into()),
        "--no-cache must preserve independent learned browser preference"
    );

    // Pair B: explicit site rule (`render = "cdp"`) wins even when a fresh compatible cache entry exists.
    let ruled_state = TempStateDir::new();
    ruled_state.write_file(
        "site-rules.json",
        serde_json::json!({ "rules": { "127.0.0.1": { "render": "cdp" } } }).to_string(),
    );
    let ruled_ctx = RuntimeContext::new(RuntimeConfig {
        cdp_url: Some(cdp.ws_url()),
        prefer_cdp: true,
        allow_local_page_cache_for_tests: true,
        ..test_runtime_config(ruled_state.path())
    })
    .unwrap();
    let seeded_rule = fetch_document(
        &ruled_ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Cronet,
            ..auto_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(!seeded_rule.cached);
    assert_eq!(seeded_rule.strategy, "markdown_mirror");

    let ruled_auto = fetch_document(&ruled_ctx, &doc_url, &auto_opts)
        .await
        .unwrap();
    assert!(!ruled_auto.cached);
    assert_eq!(ruled_auto.strategy, "cdp");
    assert_eq!(cdp.navigate_hits(), 3);
}

#[tokio::test]
async fn w1b_304_revision_loss_falls_back_unconditionally_without_overwriting_winner() {
    use pleb::http_evidence::HttpCacheEvidence;
    use pleb::policy::page_cache::{now_unix_secs, AcceptClass, PageCacheKey, PageCacheStoreInput};
    use pleb::policy::PageCacheLookup;
    use tokio::sync::Notify;

    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let got_conditional = Arc::new(Notify::new());
    let release_304 = Arc::new(Notify::new());
    let cond_hits = Arc::new(AtomicUsize::new(0));
    let uncond_hits = Arc::new(AtomicUsize::new(0));
    let (got_c, rel_c, cond_c, uncond_c) = (
        Arc::clone(&got_conditional),
        Arc::clone(&release_304),
        Arc::clone(&cond_hits),
        Arc::clone(&uncond_hits),
    );
    let server = MockHttpServer::spawn(move |req| {
        if req.raw.to_ascii_lowercase().contains("if-none-match: \"v1\"") {
            cond_c.fetch_add(1, Ordering::SeqCst);
            got_c.notify_one();
            MockHttpResponse::build(
                "304 Not Modified",
                "",
                &[("ETag", "\"v1\""), ("Cache-Control", "public, max-age=120")],
                b"",
            )
            .wait_for(Arc::clone(&rel_c))
        } else {
            uncond_c.fetch_add(1, Ordering::SeqCst);
            MockHttpResponse::build(
                "200 OK",
                "text/html; charset=utf-8",
                &[("Cache-Control", "public, max-age=300"), ("ETag", "\"v-retry\"")],
                b"<html><head><title>Retry Body</title></head><body><main><h1>Retry Body</h1><p>Unconditional retry fallback content.</p></main></body></html>",
            )
        }
    })
    .await;

    let state = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            allow_local_page_cache_for_tests: true,
            ..test_runtime_config(state.path())
        })
        .unwrap(),
    );
    let url_str = server.url("/raced");
    let key = PageCacheKey::build(&url::Url::parse(&url_str).unwrap(), AcceptClass::Html).key_hex();
    let now = now_unix_secs();

    let mut ev_v1 = HttpCacheEvidence::hop_accumulator(true);
    ev_v1.markdown_discovery_checked = true;
    ev_v1.capture_header_at("Cache-Control", "max-age=0", now);
    ev_v1.capture_header_at("ETag", "\"v1\"", now);
    let store_input = |body: &'static [u8]| PageCacheStoreInput {
        request_url: url_str.clone(),
        final_url: url_str.clone(),
        extract_base_url: None,
        navigational_links: None,
        status_code: 200,
        content_type: Some("text/html".into()),
        strategy: "http1".into(),
        content_outcome: ContentOutcome::Complete,
        body,
    };
    assert!(ctx
        .page_cache
        .store(
            ctx.page_cache.current_generation().unwrap(),
            None,
            &key,
            &store_input(b"<html><body><p>Stale v1</p></body></html>"),
            &ev_v1,
            now
        )
        .unwrap());
    let (PageCacheLookup::Stale(stale_v1), gen) =
        ctx.page_cache.lookup_with_generation(&key, now).unwrap()
    else {
        panic!("expected stale v1 entry");
    };

    let (ctx_task, url_task) = (Arc::clone(&ctx), url_str.clone());
    let fetch_task = tokio::spawn(async move {
        fetch_document(
            &ctx_task,
            &url_task,
            &FetchOptions {
                render: RenderMode::Cronet,
                respect_robots: false,
                ..Default::default()
            },
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(5), got_conditional.notified())
        .await
        .expect("expected conditional request");
    let mut ev_v2 = HttpCacheEvidence::hop_accumulator(true);
    ev_v2.markdown_discovery_checked = true;
    ev_v2.capture_header_at("Cache-Control", "public, max-age=300", now);
    ev_v2.capture_header_at("ETag", "\"v2-winner\"", now);
    assert!(ctx
        .page_cache
        .store(
            gen,
            Some(stale_v1.revision),
            &key,
            &store_input(b"<html><body><main><p>Winning v2</p></main></body></html>"),
            &ev_v2,
            now
        )
        .unwrap());

    release_304.notify_one();
    let out = tokio::time::timeout(Duration::from_secs(5), fetch_task)
        .await
        .expect("fetch must complete after unconditional retry")
        .unwrap()
        .unwrap();
    assert!(!out.cached);
    assert!(out
        .content
        .contains("Unconditional retry fallback content."));
    assert_eq!(cond_hits.load(Ordering::SeqCst), 1);
    assert_eq!(uncond_hits.load(Ordering::SeqCst), 1);

    let PageCacheLookup::Fresh(stored) = ctx.page_cache.lookup(&key, now) else {
        panic!("expected winning v2 entry to remain fresh");
    };
    assert_eq!(stored.etag.as_deref(), Some("\"v2-winner\""));
    assert!(stored.body.windows(10).any(|w| w == b"Winning v2"));
}

#[tokio::test]
async fn w1b_post_extraction_pdf_admission_commits_valid_and_evicts_stale_on_corrupt() {
    use pleb::policy::page_cache::{now_unix_secs, page_cache_stats, AcceptClass, PageCacheKey};
    use pleb::policy::PageCacheLookup;

    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let serve_corrupt = Arc::new(AtomicBool::new(false));
    let serve_corrupt_c = Arc::clone(&serve_corrupt);
    let valid_pdf = common::build_minimal_text_pdf(&["Async PDF cache admission body."]);
    let server = MockHttpServer::spawn(move |_| {
        let (cc, body): (&str, &[u8]) = if serve_corrupt_c.load(Ordering::SeqCst) {
            ("public, max-age=300", b"%PDF-1.4\ncorrupt-payload")
        } else {
            ("max-age=0", &valid_pdf)
        };
        http_response(
            "200 OK",
            "application/pdf",
            &[("Cache-Control", cc), ("ETag", "\"pdf-v1\"")],
            body,
        )
    })
    .await;

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        ..test_runtime_config(state.path())
    })
    .unwrap();
    let pdf_url = server.url("/report.pdf");
    let key = PageCacheKey::build(&url::Url::parse(&pdf_url).unwrap(), AcceptClass::Html).key_hex();
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        respect_robots: false,
        ..Default::default()
    };

    let first = fetch_document(&ctx, &pdf_url, &opts).await.unwrap();
    assert!(!first.cached);
    assert!(first.content.contains("Async PDF cache admission body."));
    assert_eq!(page_cache_stats(state.path()).entries, 1);
    assert!(matches!(
        ctx.page_cache.lookup(&key, now_unix_secs()),
        PageCacheLookup::Stale(_)
    ));

    serve_corrupt.store(true, Ordering::SeqCst);
    let err = fetch_document(&ctx, &pdf_url, &opts)
        .await
        .expect_err("corrupt PDF must fail extraction");
    assert!(matches!(err, FetchError::UnsupportedContentType { .. }));
    assert!(matches!(
        ctx.page_cache.lookup(&key, now_unix_secs()),
        PageCacheLookup::Miss
    ));
}

#[tokio::test]
async fn f10_304_refresh_reevaluates_newly_advertised_markdown_link_and_falls_back_cleanly() {
    use pleb::policy::page_cache::{now_unix_secs, AcceptClass, PageCacheKey};
    use pleb::policy::PageCacheLookup;

    let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let phase_c = Arc::clone(&phase);
    let mirror_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mirror_hits_c = Arc::clone(&mirror_hits);
    let server = MockHttpServer::spawn(move |req| {
        let path = req.route();
        let cur_phase = phase_c.load(Ordering::SeqCst);
        if path == "/doc" {
            let has_inm = req.header("if-none-match").is_some();
            if cur_phase == 0 {
                return http_response(
                    "200 OK",
                    "text/html",
                    &[("Cache-Control", "max-age=0"), ("ETag", "\"h1\"")],
                    b"<html><head><title>Doc</title></head><body><main><h1>Cached HTML</h1><p>Original HTML body content.</p></main></body></html>",
                );
            }
            assert!(has_inm, "expected conditional If-None-Match on phase {cur_phase}");
            return http_response(
                "304 Not Modified",
                "",
                &[
                    ("Cache-Control", "max-age=300"),
                    ("ETag", "\"h1\""),
                    ("Link", "</doc.md>; rel=\"alternate\"; type=\"text/markdown\""),
                ],
                b"",
            );
        }
        if path == "/doc.md" {
            mirror_hits_c.fetch_add(1, Ordering::SeqCst);
            if cur_phase == 1 {
                return http_response("500 Internal Server Error", "text/plain", &[], b"boom");
            }
            return http_response(
                "200 OK",
                "text/markdown; charset=utf-8",
                &[("Cache-Control", "max-age=300"), ("ETag", "\"m1\"")],
                b"# Markdown Alternate\n\nServed from newly advertised Link header.\n",
            );
        }
        http_response("404 Not Found", "text/plain", &[], b"missing")
    })
    .await;

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        ..test_runtime_config(state.path())
    })
    .unwrap();
    let doc_url = server.url("/doc");
    let key = PageCacheKey::build(&url::Url::parse(&doc_url).unwrap(), AcceptClass::Html).key_hex();
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        respect_robots: false,
        ..Default::default()
    };

    // 1. Seed cache with stale-validator HTML that had no Markdown advertisement.
    let first = fetch_document(&ctx, &doc_url, &opts).await.unwrap();
    assert!(!first.cached);
    assert!(first.content.contains("Cached HTML"));
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 0);

    // 2. 304 advertises /doc.md, but /doc.md returns 500 -> fall back to cached HTML and
    //    do NOT mark HTML as negatively discovered.
    phase.store(1, Ordering::SeqCst);
    let fallback = fetch_document(&ctx, &doc_url, &opts).await.unwrap();
    assert!(fallback.cached);
    assert!(fallback.content.contains("Cached HTML"));
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1);
    match ctx.page_cache.lookup(&key, now_unix_secs()) {
        PageCacheLookup::Fresh(entry) => assert!(
            !entry.markdown_discovery_checked,
            "failed mirror discovery after 304 must not leave HTML marked negatively discovered"
        ),
        other => panic!("expected fresh fallback HTML entry, got {other:?}"),
    }

    // 3. Re-seed as stale via a short-lived overwrite, then return 304 advertising healthy /doc.md.
    phase.store(0, Ordering::SeqCst);
    let no_cache_opts = FetchOptions {
        no_cache: true,
        ..opts.clone()
    };
    let _ = fetch_document(&ctx, &doc_url, &no_cache_opts)
        .await
        .unwrap();
    let existing_rev = match ctx.page_cache.lookup(&key, now_unix_secs()) {
        PageCacheLookup::Fresh(entry) | PageCacheLookup::Stale(entry) => Some(entry.revision),
        PageCacheLookup::Miss => None,
    };
    let stored = ctx
        .page_cache
        .store(
            ctx.page_cache.current_generation().unwrap(),
            existing_rev,
            &key,
            &pleb::policy::PageCacheStoreInput {
                request_url: doc_url.clone(),
                final_url: doc_url.clone(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".to_string()),
                strategy: "http1".to_string(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"<html><head><title>Doc</title></head><body><main><h1>Cached HTML</h1><p>Original HTML body content.</p></main></body></html>",
            },
            &{
                let mut ev = pleb::transport::HttpCacheEvidence {
                    cache_evidence_complete: true,
                    markdown_discovery_checked: true,
                    ..Default::default()
                };
                ev.capture_header_at("Cache-Control", "max-age=0", now_unix_secs());
                ev.capture_header_at("ETag", "\"h1\"", now_unix_secs());
                ev
            },
            now_unix_secs(),
        )
        .unwrap();
    assert!(stored, "expected stale HTML re-seed to commit");

    phase.store(2, Ordering::SeqCst);
    let discovered = fetch_document(&ctx, &doc_url, &opts).await.unwrap();
    assert_eq!(discovered.strategy, "markdown_mirror");
    assert!(discovered.content.contains("Markdown Alternate"));
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 2);
}
