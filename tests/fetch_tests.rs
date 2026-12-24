mod common;

use common::TempStateDir;

use flate2::write::GzEncoder;
use flate2::Compression;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::crawl::{crawl, map, CrawlOptions, DocumentLeafKind, MapOptions, TraversalStopReason};
use pleb::extract::{ExtractOptions, ExtractionScope, OutputFormat};
use pleb::fetch::{
    batch_exit_code, fetch_batch, fetch_document, fetch_raw, parse_batch_stdin, BatchFetchOptions,
    BatchItemResult, FetchError, FetchOptions,
};
use pleb::policy::{
    parse_markdown_link_header, resolve_raw_source_candidate, RawSourceKind, RenderMode, SourceMode,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_server() -> String {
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
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let response: Vec<u8> = match path {
                    "/inventory/index" => http_response("200 OK","text/html",include_bytes!("corpus/frontier_map_inventory.html")),
                    "/inventory/sitemap.xml" => {
                        let urls = ["A", "B", "C"].map(|path| format!("<url><loc>http://{addr}/ref/{path}</loc></url>")).join("");
                        http_response("200 OK","application/xml",format!("<urlset>{urls}</urlset>").as_bytes())
                    }
                    "/page" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Mock Page</title></head><body><nav>NavLinks</nav><main><h1>Hello</h1><p>Main body content.</p></main></body></html>",
                    ),
                    "/docs/sub/entry" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Nested</title></head><body><main><a href=\"guide?utm_source=x&amp;v=1\">Guide</a></main></body></html>",
                    ),
                    "/redirect" => {
                        b"HTTP/1.1 302 Found\r\nLocation: /docs/sub/entry\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                    }
                    "/data.json" => http_response(
                        "200 OK",
                        "application/json",
                        br#"{"ok":true,"count":42}"#,
                    ),
                    "/doc.pdf" => http_response(
                        "200 OK",
                        "application/pdf",
                        b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n",
                    ),
                    "/logo.svg" => http_response(
                        "200 OK",
                        "image/svg+xml",
                        b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
                    ),
                    "/latin1" => http_response(
                        "200 OK",
                        "text/html; charset=iso-8859-1",
                        b"<html><body><p>Caf\xe9 menu</p></body></html>",
                    ),
                    "/missing.png" => http_response(
                        "404 Not Found",
                        "image/png",
                        b"\x89PNG\r\n\x1a\n",
                    ),
                    "/blocked" => http_response("403 Forbidden", "text/html", b"Access denied"),
                    "/missing" => http_response("404 Not Found", "text/plain", b"Not found"),
                    "/robots.txt" => http_response(
                        "200 OK",
                        "text/plain",
                        b"User-agent: *\nDisallow: /private\n",
                    ),
                    "/private" => http_response(
                        "200 OK",
                        "text/html",
                        b"<html><body><p>Private content</p></body></html>",
                    ),
                    "/binary" => http_response(
                        "200 OK",
                        "application/octet-stream",
                        &[0x00, 0xFF, 0xFE, 0x41, 0x42],
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"unknown"),
                };

                let _ = socket.write_all(&response).await;
            });
        }
    });

    format!("http://{}", addr)
}

fn http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut bytes = header.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

#[tokio::test]
async fn localhost_google_challenge_precedes_meta_refresh() {
    // A loopback HTTP proxy preserves the Google host without external DNS.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = proxy.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let targets = Arc::new(AtomicUsize::new(0));
    let hits = requests.clone();
    let follows = targets.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = proxy.accept().await {
            let mut buf = [0; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            let body = if request
                .lines()
                .next()
                .unwrap_or_default()
                .contains("/sorry/index")
            {
                hits.fetch_add(1, Ordering::SeqCst);
                r#"<html><head><meta http-equiv="refresh" content="0; url=/destination"></head><body>unusual traffic</body></html>"#
            } else {
                follows.fetch_add(1, Ordering::SeqCst);
                "destination"
            };
            let _ = socket
                .write_all(&http_response("200 OK", "text/html", body.as_bytes()))
                .await;
        }
    });
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().into(),
        proxy: pleb::transport::ProxyPolicy::Explicit(format!("http://{addr}")),
        no_web_bot_auth: true,
        ..Default::default()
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
    server.abort();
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
    let base = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let cronet_opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    // 1. HTML fetch strips nav and keeps main content.
    let page = fetch_document(&ctx, &format!("{base}/page"), &cronet_opts)
        .await
        .unwrap();
    assert_eq!(page.status_code, 200);
    assert_eq!(page.title.as_deref(), Some("Mock Page"));
    assert!(page.content.contains("Main body content."));
    assert!(!page.content.contains("NavLinks"));

    // 2. Redirect captures final_url and resolves relative links against post-redirect path.
    let redir = fetch_document(&ctx, &format!("{base}/redirect"), &cronet_opts)
        .await
        .unwrap();
    assert!(redir.final_url.ends_with("/docs/sub/entry"));
    assert!(redir
        .content
        .contains(&format!("[Guide]({base}/docs/sub/guide?v=1)")));

    // 3. JSON projects into structured Markdown.
    let json_doc = fetch_document(&ctx, &format!("{base}/data.json"), &cronet_opts)
        .await
        .unwrap();
    assert!(json_doc.content.contains("## Summary"));
    assert!(json_doc.content.contains("| count | 42 |"));
    assert!(json_doc.content.contains("| ok | true |"));
    assert!(json_doc.title.is_none());

    // 4. 403 returns FetchError::Blocked with exit code 2.
    let err_403 = fetch_document(&ctx, &format!("{base}/blocked"), &cronet_opts)
        .await
        .unwrap_err();
    assert!(matches!(err_403, FetchError::Blocked { status: 403, .. }));
    assert_eq!(err_403.exit_code(), 2);

    // 5. 404 returns FetchError::HttpError with exit code 3.
    let err_404 = fetch_document(&ctx, &format!("{base}/missing"), &cronet_opts)
        .await
        .unwrap_err();
    assert!(matches!(err_404, FetchError::HttpError { status: 404, .. }));
    assert_eq!(err_404.exit_code(), 3);

    // 6. robots.txt is skipped by default and enforced when respect_robots=true.
    let allowed = fetch_document(&ctx, &format!("{base}/private"), &cronet_opts)
        .await
        .unwrap();
    assert!(allowed.content.contains("Private content"));

    let robots_opts = FetchOptions {
        respect_robots: true,
        extract: ExtractOptions {
            format: OutputFormat::Markdown,
            ..Default::default()
        },
        ..cronet_opts.clone()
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
    let err_pdf = fetch_document(&ctx, &format!("{base}/doc.pdf"), &cronet_opts)
        .await
        .unwrap_err();
    assert!(matches!(err_pdf, FetchError::UnsupportedContentType { .. }));
    assert_eq!(err_pdf.exit_code(), 5);

    let err_bin = fetch_document(&ctx, &format!("{base}/binary"), &cronet_opts)
        .await
        .unwrap_err();
    assert_eq!(err_bin.exit_code(), 5);

    let svg = fetch_document(&ctx, &format!("{base}/logo.svg"), &cronet_opts)
        .await
        .unwrap();
    assert!(svg
        .content
        .contains("[SVG graphic: no embedded text labels"));

    let latin1 = fetch_document(&ctx, &format!("{base}/latin1"), &cronet_opts)
        .await
        .unwrap();
    assert!(latin1.content.contains("Caf"));

    let err_404_png = fetch_document(&ctx, &format!("{base}/missing.png"), &cronet_opts)
        .await
        .unwrap_err();
    assert!(matches!(
        err_404_png,
        FetchError::HttpError { status: 404, .. }
    ));
    assert_eq!(err_404_png.exit_code(), 3);

    drop(ctx);
}

#[tokio::test]
async fn fetch_concurrent_requests_and_clean_teardown() {
    let base = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    let u1 = format!("{base}/page");
    let u2 = format!("{base}/data.json");
    let u3 = format!("{base}/redirect");
    let u4 = format!("{base}/logo.svg");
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

    drop(ctx);
}

#[tokio::test]
async fn fetch_enforces_max_response_bytes() {
    let base = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        max_response_bytes: Some(16),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    let err_doc = fetch_document(&ctx, &format!("{base}/page"), &opts)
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

    let err_raw = fetch_raw(&ctx, &format!("{base}/page"), false)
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

    drop(ctx);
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

    let base = spawn_mock_server().await;
    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap(),
    );

    let batch_opts = BatchFetchOptions {
        fetch: FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
        concurrency: 4,
        metadata_only: true,
    };

    let mut streamed = 0usize;
    let mut mixed = fetch_batch(
        Arc::clone(&ctx),
        vec![
            format!("{base}/page"),
            format!("{base}/missing"),
            format!("{base}/data.json"),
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
    let mixed_items: Vec<BatchItemResult> = mixed.into_iter().map(|(_, item)| item).collect();
    assert_eq!(batch_exit_code(&mixed_items), 4);

    let all_404 = fetch_batch(
        Arc::clone(&ctx),
        vec![format!("{base}/missing"), format!("{base}/missing2")],
        batch_opts.clone(),
        |_, _| {},
    )
    .await;
    let all_404_items: Vec<BatchItemResult> = all_404.into_iter().map(|(_, i)| i).collect();
    assert_eq!(batch_exit_code(&all_404_items), 3);

    let hetero = fetch_batch(
        Arc::clone(&ctx),
        vec![format!("{base}/blocked"), format!("{base}/missing")],
        batch_opts,
        |_, _| {},
    )
    .await;
    let hetero_items: Vec<BatchItemResult> = hetero.into_iter().map(|(_, i)| i).collect();
    assert_eq!(batch_exit_code(&hetero_items), 1);

    drop(ctx);
}

#[tokio::test]
async fn crawl_updates_origin_after_seed_redirect() {
    // Target origin serves /home linking to /child and back to /home.
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_base = format!("http://{}", target_listener.local_addr().unwrap());
    let target_base_srv = target_base.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = target_listener.accept().await else {
                break;
            };
            let base = target_base_srv.clone();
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
                let resp = match path {
                    "/home" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!(
                            "<html><head><title>Home</title></head><body><main>\
                             <a href=\"{base}/home\">Self</a>\
                             <a href=\"/child\">Child</a>\
                             </main></body></html>"
                        )
                        .as_bytes(),
                    ),
                    "/child" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Child</title></head><body><main><p>Child body</p></main></body></html>",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    // Seed origin redirects /start -> target_base/home (different origin).
    let seed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed_base = format!("http://{}", seed_listener.local_addr().unwrap());
    let redirect_target = format!("{target_base}/home");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = seed_listener.accept().await else {
                break;
            };
            let loc = redirect_target.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 301 Moved Permanently\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let res = crawl(
        &ctx,
        &format!("{seed_base}/start"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 5,
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            respect_robots: false,
            path_filter: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(res.seed_final_origin.as_deref(), Some(target_base.as_str()));
    let urls: Vec<&str> = res.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            format!("{target_base}/home"),
            format!("{target_base}/child")
        ]
    );
}

#[tokio::test]
async fn crawl_enforces_max_pages_and_deterministic_order_under_concurrency() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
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

                // Stagger delays so /p1 finishes AFTER /p2 and /p3 to test deterministic sorting.
                let delay_ms = match path {
                    "/p1" => 180,
                    "/p2" => 60,
                    "/p3" => 10,
                    _ => 0,
                };
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }

                let resp = match path {
                    "/" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Seed</title></head><body><main>\
                          <a href=\"/p1\">P1</a>\
                          <a href=\"/p2\">P2</a>\
                          <a href=\"/p3\">P3</a>\
                          <a href=\"/p4\">P4</a>\
                          <a href=\"/p5\">P5</a>\
                          </main></body></html>",
                    ),
                    "/p1" | "/p2" | "/p3" | "/p4" | "/p5" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!("<html><head><title>{path}</title></head><body><main><p>Body {path}</p></main></body></html>")
                            .as_bytes(),
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let res = crawl(
        &ctx,
        &format!("{base}/"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 4,
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            respect_robots: false,
            path_filter: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(res.pages.len(), 4);
    let urls: Vec<&str> = res.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            format!("{base}/"),
            format!("{base}/p1"),
            format!("{base}/p2"),
            format!("{base}/p3"),
        ]
    );
}

#[tokio::test]
async fn crawl_propagates_seed_error_and_skips_broken_child_links() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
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
                let resp = match path {
                    "/seed-ok" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Seed OK</title></head><body><main><a href=\"/broken-child\">Broken</a><a href=\"/good-child\">Good</a></main></body></html>",
                    ),
                    "/good-child" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Good Child</title></head><body><main><p>Recovered child.</p></main></body></html>",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let opts = CrawlOptions {
        max_depth: 1,
        max_pages: 5,
        format: OutputFormat::Markdown,
        scope: ExtractionScope::Clean,
        respect_robots: false,
        path_filter: None,
        ..Default::default()
    };

    let seed_err = crawl(&ctx, &format!("{base}/missing-seed"), opts.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        seed_err.downcast_ref::<FetchError>(),
        Some(FetchError::HttpError { status: 404, .. })
    ));

    let res = crawl(&ctx, &format!("{base}/seed-ok"), opts).await.unwrap();
    let urls: Vec<&str> = res.pages.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![format!("{base}/seed-ok"), format!("{base}/good-child")]
    );
}

#[tokio::test]
async fn robots_cache_coalesces_concurrent_cold_requests() {
    let robots_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&robots_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let base_srv = base.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_srv);
            let origin = base_srv.clone();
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
                if path == "/robots.txt" {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let body = format!(
                        "User-agent: *\nDisallow: /secret\nSitemap: {origin}/custom-map.xml\n"
                    );
                    let _ = socket
                        .write_all(&http_response("200 OK", "text/plain", body.as_bytes()))
                        .await;
                } else if path == "/custom-map.xml" {
                    let body = format!(
                        r#"<urlset><url><loc>{origin}/from-custom-map</loc></url></urlset>"#
                    );
                    let _ = socket
                        .write_all(&http_response("200 OK", "application/xml", body.as_bytes()))
                        .await;
                } else {
                    let _ = socket
                        .write_all(&http_response("404 Not Found", "text/plain", b"missing"))
                        .await;
                }
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap(),
    );

    let mut handles = Vec::new();
    for i in 0..8 {
        let ctx_clone = Arc::clone(&ctx);
        let url = if i % 2 == 0 {
            format!("{base}/public/{i}")
        } else {
            format!("{base}/secret/{i}")
        };
        handles.push(tokio::spawn(async move {
            let client = ctx_clone.client().unwrap();
            ctx_clone.robots.is_allowed(&client, &url).await
        }));
    }

    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.unwrap());
    }
    for (i, allowed) in results.into_iter().enumerate() {
        assert_eq!(allowed, i % 2 == 0);
    }

    let mapped = map(
        &ctx,
        &format!("{base}/"),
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let base_srv = base.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let origin = base_srv.clone();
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

                let resp = match path {
                    "/robots.txt" => http_response(
                        "200 OK",
                        "text/plain",
                        format!(
                            "User-agent: *\nDisallow: /blocked-by-robots\nSitemap: {origin}/gz-sitemap.xml.gz\n"
                        )
                        .as_bytes(),
                    ),
                    // Depth 0: namespaced sitemapindex with a cycle back to itself + depth chain.
                    "/sitemap.xml" => http_response(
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
                    "/index-d1.xml" => http_response(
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
                    "/leaf-d2.xml" => http_response(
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
                    "/index-d2.xml" => http_response(
                        "200 OK",
                        "application/xml",
                        format!(
                            r#"<sitemapindex><sitemap><loc>{origin}/index-d3.xml</loc></sitemap></sitemapindex>"#
                        )
                        .as_bytes(),
                    ),
                    "/index-d3.xml" => http_response(
                        "200 OK",
                        "application/xml",
                        format!(
                            r#"<sitemapindex><sitemap><loc>{origin}/too-deep-d4.xml</loc></sitemap></sitemapindex>"#
                        )
                        .as_bytes(),
                    ),
                    "/too-deep-d4.xml" => http_response(
                        "200 OK",
                        "application/xml",
                        format!(r#"<urlset><url><loc>{origin}/too-deep-page</loc></url></urlset>"#)
                            .as_bytes(),
                    ),
                    // Raw gzip-compressed sitemap discovered from robots.txt Sitemap: directive.
                    "/gz-sitemap.xml.gz" => {
                        let xml = format!(
                            r#"<urlset><url><loc>{origin}/from-gzip</loc></url></urlset>"#
                        );
                        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                        encoder.write_all(xml.as_bytes()).unwrap();
                        let gz_bytes = encoder.finish().unwrap();
                        http_response("200 OK", "application/gzip", &gz_bytes)
                    }
                    "/" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><body><main><p>Home</p></main></body></html>",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let res = map(
        &ctx,
        &format!("{base}/"),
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

    assert!(res.urls.contains(&format!("{base}/from-gzip")));
    assert!(res.urls.contains(&format!("{base}/from-cdata?a=1&b=2")));
    assert!(res.urls.contains(&format!("{base}/from-entity?x=1&y=2")));
    assert!(!res.urls.iter().any(|u| u.contains("blocked-by-robots")));
    assert!(!res.urls.iter().any(|u| u.contains("other.example.com")));
    assert!(!res.urls.iter().any(|u| u.contains("too-deep-page")));
    assert_eq!(res.from_sitemap, 3);
}

#[tokio::test]
async fn adversarial_corrupt_gzip_sitemap_is_skipped_without_breaking_valid_sitemap() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let base_srv = base.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let origin = base_srv.clone();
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
                let resp = match path {
                    "/robots.txt" => http_response(
                        "200 OK",
                        "text/plain",
                        format!("User-agent: *\nSitemap: {origin}/corrupt.xml.gz\n").as_bytes(),
                    ),
                    // Valid gzip magic bytes followed by corrupted deflate stream.
                    "/corrupt.xml.gz" => http_response(
                        "200 OK",
                        "application/gzip",
                        b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xffCORRUPT_DEFLATE_PAYLOAD",
                    ),
                    "/sitemap.xml" => http_response(
                        "200 OK",
                        "application/xml",
                        format!(
                            r#"<urlset><url><loc>{origin}/survived-corrupt-gz</loc></url></urlset>"#
                        )
                        .as_bytes(),
                    ),
                    "/" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><body><main><p>Home</p></main></body></html>",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let res = map(
        &ctx,
        &format!("{base}/"),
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

    assert!(res.urls.contains(&format!("{base}/survived-corrupt-gz")));
    assert_eq!(res.from_sitemap, 1);
}

#[tokio::test]
async fn adversarial_fetch_document_decodes_windows1252_over_http() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let body: &[u8] = b"<!DOCTYPE html><html><head><title>Caf\xe9</title></head><body><main><h1>Caf\xe9</h1><p>Price \x8012 \x97 \x93ok\x94</p></main></body></html>";
            let resp = http_response("200 OK", "text/html; charset=windows-1252", body);
            let _ = socket.write_all(&resp).await;
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();

    let out = fetch_document(&ctx, &format!("{base}/cafe"), &FetchOptions::default())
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
async fn assert_cef_challenge_is_terminal(render: RenderMode) {
    use std::os::unix::fs::PermissionsExt;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/challenge", listener.local_addr().unwrap());
    let http_requests = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&http_requests);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0; 4096];
            if socket.read(&mut request).await.unwrap_or(0) > 0 {
                requests.fetch_add(1, Ordering::SeqCst);
                let _ = socket
                    .write_all(&http_response(
                        "200 OK",
                        "text/html",
                        b"<main>Network response</main>",
                    ))
                    .await;
            }
        }
    });

    let state_dir = TempStateDir::new();
    let cef_dir = state_dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let count_file = state_dir.path().join("invocations.log");

    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
import json, sys

count_path = {count_path:?}
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    with open(count_path, "a") as f:
        f.write(req["url"] + "\n")
    html = b"<html><head><title>Just a moment...</title></head><body><div id='cf-challenge-running'>Checking your browser before accessing</div></body></html>"
    hdr = {{
        "status_code": 403,
        "final_url": req["url"],
        "html_bytes": len(html),
        "error": None,
        "error_kind": None,
    }}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
        count_path = count_file,
        platform = pleb::transport::cef::expected_platform_sandbox()
    );

    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(10),
        cef_timeout: Duration::from_secs(10),
        cef_renderer_executable: Some(renderer_bin),
        daemon_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();

    let key = pleb::policy::SiteCache::key(&url::Url::parse(&url).unwrap());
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

    let result = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render,
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await;
    server.abort();
    assert_eq!(http_requests.load(Ordering::SeqCst), 0);
    let err = result.unwrap_err();

    assert!(
        matches!(err, FetchError::Challenge { status: 403, .. }),
        "expected FetchError::Challenge, got {err:?}"
    );
    assert_eq!(err.exit_code(), 2);

    let invocations = std::fs::read_to_string(&count_file).unwrap();
    assert_eq!(
        invocations.lines().count(),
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
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    use std::os::unix::fs::PermissionsExt;
    let cef_dir = state_dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
import json, sys
open({marker:?}, "a").close()

sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    html = b"<html><head><title>Just a moment...</title></head><body><div id='cf-challenge-running'>Checking your browser before accessing</div></body></html>"
    if {success}:
        html = b"<main><h1>Rendered</h1><p>Complete browser content for this page.</p></main>"
    hdr = {{"status_code": 200 if {success} else 403, "final_url": req["url"], "html_bytes": len(html), "error": None, "error_kind": None}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
        success = usize::from(success),
        marker = state_dir.path().join("spawned"),
        platform = pleb::transport::cef::expected_platform_sandbox()
    );
    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(10),
        cef_timeout: Duration::from_secs(10),
        cef_renderer_executable: Some(renderer_bin),
        no_web_bot_auth: true,
        ..Default::default()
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
        let result =
            fetch_document(&ctx, &format!("{origin}{path}"), &FetchOptions::default()).await;
        assert!(
            matches!(result, Err(FetchError::Challenge { .. })),
            "{path}: expected FetchError::Challenge, got {:?}",
            result.map(|out| out.warning)
        );

        // Static-first must reach the same renderer for ordinary blocks and
        // incomplete HTML, without replacing an existing browser preference.
        for route in [path, "/unmounted"] {
            let url = format!("{origin}{route}");
            let key = pleb::policy::SiteCache::key(&url::Url::parse(&url).unwrap());
            ctx.site_cache.record(&key, "cef");
            let options = FetchOptions {
                extract: ExtractOptions {
                    reveal: pleb::extract::RevealPolicy::Tabs,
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
    let marker = state.path().join("spawned");
    let seed = |path: &str, body: &[u8]| {
        let url = format!("https://example.org/{path}");
        let key = PageCacheKey::build(&url.parse().unwrap(), AcceptClass::Html).key_hex();
        let cache = &ctx.page_cache;
        assert!(cache
            .store(
                cache.current_generation(),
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
                    content_outcome: pleb::fetch::ContentOutcome::Complete,
                    body
                },
                &HttpCacheEvidence {
                    cache_evidence_complete: true,
                    anonymous_cache_request: true,
                    cache_control: vec!["public, max-age=300".into()],
                    ..Default::default()
                },
                now_unix_secs()
            )
            .unwrap());
        url
    };
    let opts = FetchOptions {
        render: RenderMode::Auto,
        extract: ExtractOptions {
            reveal: pleb::extract::RevealPolicy::All,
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
    let key = pleb::policy::SiteCache::key(&url.parse().unwrap());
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
    use std::os::unix::fs::PermissionsExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let body = b"<html><head><title>Just a moment...</title></head><body><script src=\"https://challenges.cloudflare.com/turnstile/v0/api.js\"></script></body></html>";
                let _ = socket
                    .write_all(&http_response("403 Forbidden", "text/html", body))
                    .await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let cef_dir = state_dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let count_file = state_dir.path().join("auto_challenge_cef.log");

    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
import json, sys

with open({count_path:?}, "a") as f:
    f.write("spawned\n")
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()
"#,
        count_path = count_file,
        platform = pleb::transport::cef::expected_platform_sandbox()
    );
    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        cef_renderer_executable: Some(renderer_bin),
        ..Default::default()
    })
    .unwrap();

    let err = fetch_document(
        &ctx,
        &format!("{base}/cf"),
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
    use std::os::unix::fs::PermissionsExt;

    let state_dir = TempStateDir::new();
    let cef_dir = state_dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let count_file = state_dir.path().join("retry_invocations.log");

    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
import json, sys

count_path = {count_path:?}
attempt = 0
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    attempt += 1
    req = json.loads(line)
    with open(count_path, "a") as f:
        f.write(str(attempt) + "\n")
    if attempt == 1:
        html = b""
        status = 0
    else:
        html = b"<html><head><title>Recovered</title></head><body><main><h1>Recovered</h1><p>Second CEF attempt succeeded cleanly.</p></main></body></html>"
        status = 200
    hdr = {{
        "status_code": status,
        "final_url": req["url"],
        "html_bytes": len(html),
        "error": None,
        "error_kind": None,
    }}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
        count_path = count_file,
        platform = pleb::transport::cef::expected_platform_sandbox()
    );

    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(10),
        cef_timeout: Duration::from_secs(10),
        cef_renderer_executable: Some(renderer_bin),
        ..Default::default()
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

    let invocations = std::fs::read_to_string(&count_file).unwrap();
    assert_eq!(
        invocations.lines().count(),
        2,
        "non-challenge empty CEF render should still retry once"
    );
}

#[tokio::test]
async fn source_negotiation_dot_md_probe_and_bypass_modes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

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

                let resp = match path {
                    "/docs/guide" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>HTML Guide</title></head><body><main><p>HTML body</p></main></body></html>",
                    ),
                    "/docs/guide.md" => http_response(
                        "200 OK",
                        "text/markdown; charset=utf-8",
                        b"# Markdown Guide\n\nClean markdown mirror from dot-md probe.",
                    ),
                    "/docs/soft404" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Real Page</title></head><body><main><p>Real HTML content</p></main></body></html>",
                    ),
                    "/docs/soft404.md" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><body>Soft 404 HTML page</body></html>",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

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
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();

    // 1. SourceMode::Negotiate probes <path>.md when HTML lacks an alternate link.
    let negotiate_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Negotiate,
        ..Default::default()
    };
    let res = fetch_document(&ctx, &format!("{base}/docs/guide"), &negotiate_opts)
        .await
        .unwrap();
    assert_eq!(res.strategy, "markdown_mirror");
    assert!(res.final_url.ends_with("/docs/guide"));
    assert!(res
        .content
        .contains("Clean markdown mirror from dot-md probe."));

    // 2. Soft-404 HTML returned for <path>.md is rejected; original HTML is kept.
    let soft404 = fetch_document(&ctx, &format!("{base}/docs/soft404"), &negotiate_opts)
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
    let none_res = fetch_document(&ctx, &format!("{base}/docs/guide"), &none_opts)
        .await
        .unwrap();
    assert_ne!(none_res.strategy, "markdown_mirror");
    assert!(none_res.content.contains("HTML body"));

    // 4. OutputFormat::Html bypasses structured source resolution even with SourceMode::Negotiate.
    let html_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Negotiate,
        extract: ExtractOptions {
            format: OutputFormat::Html,
            ..Default::default()
        },
        ..Default::default()
    };
    let html_res = fetch_document(&ctx, &format!("{base}/docs/guide"), &html_opts)
        .await
        .unwrap();
    assert_ne!(html_res.strategy, "markdown_mirror");
    assert!(html_res.content.contains("<p>HTML body</p>"));
}

#[tokio::test]
async fn source_negotiation_follows_http_link_html_alternate_and_accept_markdown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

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
                let accepts_markdown = req.lines().any(|line| {
                    line.split_once(':').is_some_and(|(k, v)| {
                        k.trim().eq_ignore_ascii_case("accept")
                            && v.to_ascii_lowercase().contains("text/markdown")
                    })
                });

                let resp: Vec<u8> = match path {
                    "/pricing" if accepts_markdown => http_response("200 OK","text/markdown",b"Monthly plans and limits."),
                    "/pricing" => http_response("200 OK","text/html",br#"<title>Pricing guide</title><meta name="author" content="Example Team"><meta property="article:published_time" content="2026-08-01"><link rel="alternate" type="text/markdown" href="/pricing#markdown"><main>Pricing details <a href="/html-only">Compare plans</a></main>"#),
                    "/ignore" if accepts_markdown => http_response("200 OK","text/markdown",b"<!doctype html><html><body>Incorrect MIME</body></html>"),
                    "/plain-alt" => http_response("200 OK","text/html",br#"<meta name=author content=Inherited><link rel="alternate" type="text/markdown" href="/plain"><main>Fallback</main>"#),
                    "/plain" => http_response("200 OK","text/plain",b"---\nauthor: Explicit Author\n---\n\nPlans\n<script type='application/ld+json'>{\"name\":\"Hidden\"}</script>"),
                    "/ignore" => http_response("200 OK","text/html",br#"<link rel="alternate" type="text/markdown" href="/ignore"><main>Ordinary pricing page</main>"#),
                    "/link-header" => {
                        let body = b"<html><head><title>HTML Chrome</title></head><body><main><p>Heavy HTML page.</p></main></body></html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nLink: </mirrors/link-header.md>; rel=\"alternate\"; type=\"text/markdown\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let mut out = hdr.into_bytes();
                        out.extend_from_slice(body);
                        out
                    }
                    "/mirrors/link-header.md" => http_response(
                        "200 OK",
                        "text/markdown; charset=utf-8",
                        b"---\ntitle: Link Mirror Title\n---\n\nFrom HTTP Link header with [Sibling](./sibling.md).\n",
                    ),
                    "/html-alternate" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>HTML Alternate Page</title><meta name=author content=Editor><link rel=\"alternate\" type=\"text/markdown\" href=\"/mirrors/html-alt.md\"></head><body><main><p>HTML fallback body.</p></main></body></html>",
                    ),
                    "/mirrors/html-alt.md" => http_response(
                        "200 OK",
                        "text/markdown; charset=utf-8",
                        b"---\ntitle: HTML Alt Mirror\n---\n\nFrom HTML head link alternate.\n",
                    ),
                    "/binary-mirror" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Binary Mirror Fallback</title><link rel=\"alternate\" type=\"text/markdown\" href=\"/mirrors/fake-png.md\"></head><body><main><p>Safe HTML fallback.</p></main></body></html>",
                    ),
                    "/mirrors/fake-png.md" => http_response(
                        "200 OK",
                        "text/markdown; charset=utf-8",
                        b"\x89PNG\r\n\x1a\n\x00\x00binary-disguised-as-markdown",
                    ),
                    "/challenged-mirror" => http_response(
                        "200 OK",
                        "text/html",
                        b"<html><head><title>Guide</title><link rel='alternate' type='text/markdown' href='/mirrors/challenge.md'></head><body><main><p>Guide fallback.</p></main></body></html>",
                    ),
                    "/mirrors/challenge.md" => http_response(
                        "503 Service Unavailable",
                        "text/markdown",
                        b"<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing... /cdn-cgi/challenge-platform/</body></html>",
                    ),
                    "/negotiable" => {
                        if accepts_markdown {
                            http_response(
                                "200 OK",
                                "text/markdown; charset=utf-8",
                                b"# Negotiated Markdown\n\nServed directly via Accept header.\n",
                            )
                        } else {
                            http_response(
                                "200 OK",
                                "text/html; charset=utf-8",
                                b"<html><head><title>Default Chrome HTML</title></head><body><main><p>Standard HTML response.</p></main></body></html>",
                            )
                        }
                    }
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();

    let auto_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Auto,
        ..Default::default()
    };

    let plain = fetch_document(&ctx, &format!("{base}/plain-alt"), &auto_opts)
        .await
        .unwrap();
    assert_eq!(plain.author.as_deref(), Some("Explicit Author"));
    assert!(plain.content.contains("Plans") && !plain.content.contains("Hidden"));
    let fetched =
        pleb::fetch::fetch_document_with_links(&ctx, &format!("{base}/pricing"), &auto_opts, true)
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
    let ignored = fetch_document(&ctx, &format!("{base}/ignore"), &auto_opts)
        .await
        .unwrap();
    assert!(ignored.content.contains("Ordinary pricing page"));
    assert_ne!(ignored.strategy, "markdown_negotiated");

    // 1. HTTP Link header Markdown mirror follow in SourceMode::Auto.
    let link_res = fetch_document(&ctx, &format!("{base}/link-header"), &auto_opts)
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
    let alt_res = fetch_document(&ctx, &format!("{base}/html-alternate"), &auto_opts)
        .await
        .unwrap();
    assert_eq!(alt_res.strategy, "markdown_mirror");
    assert_eq!(alt_res.author.as_deref(), Some("Editor"));
    assert!(alt_res.final_url.ends_with("/html-alternate"));
    assert_eq!(alt_res.title.as_deref(), Some("HTML Alt Mirror"));
    assert!(alt_res.content.contains("From HTML head link alternate."));
    assert!(!alt_res.content.contains("HTML fallback body."));

    // 3. SourceMode::Auto preserves default Chrome Accept header (does NOT negotiate Markdown).
    let auto_neg = fetch_document(&ctx, &format!("{base}/negotiable"), &auto_opts)
        .await
        .unwrap();
    assert_ne!(auto_neg.strategy, "markdown_negotiated");
    assert!(auto_neg.content.contains("Standard HTML response."));

    // 4. SourceMode::Negotiate sends Accept: text/markdown and returns strategy == "markdown_negotiated".
    let negotiate_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Negotiate,
        ..Default::default()
    };
    let neg_res = fetch_document(&ctx, &format!("{base}/negotiable"), &negotiate_opts)
        .await
        .unwrap();
    assert_eq!(neg_res.strategy, "markdown_negotiated");
    assert_eq!(neg_res.title.as_deref(), Some("Negotiated Markdown"));
    assert!(neg_res
        .content
        .contains("Served directly via Accept header."));

    // 5. SourceMode::Literal and OutputFormat::Html bypass HTTP Link and HTML <link> mirrors.
    let none_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Literal,
        ..Default::default()
    };
    let none_link = fetch_document(&ctx, &format!("{base}/link-header"), &none_opts)
        .await
        .unwrap();
    assert_ne!(none_link.strategy, "markdown_mirror");
    assert!(none_link.content.contains("Heavy HTML page."));

    let html_opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Auto,
        extract: ExtractOptions {
            format: OutputFormat::Html,
            ..Default::default()
        },
        ..Default::default()
    };
    let html_alt = fetch_document(&ctx, &format!("{base}/html-alternate"), &html_opts)
        .await
        .unwrap();
    assert_ne!(html_alt.strategy, "markdown_mirror");
    assert!(html_alt.content.contains("HTML fallback body."));

    // 6. Binary PNG/NUL payload disguised as text/markdown mirror is rejected and falls back to HTML.
    let bin_fallback = fetch_document(&ctx, &format!("{base}/binary-mirror"), &auto_opts)
        .await
        .unwrap();
    assert_ne!(bin_fallback.strategy, "markdown_mirror");
    let challenge = fetch_document(&ctx, &format!("{base}/challenged-mirror"), &auto_opts)
        .await
        .unwrap_err();
    assert_eq!(challenge.exit_code(), 2);
    assert!(matches!(
        challenge,
        FetchError::Challenge { status: 503, url, .. } if url == format!("{base}/mirrors/challenge.md")
    ));
    assert!(bin_fallback.content.contains("Safe HTML fallback."));
}

#[tokio::test]
async fn adversarial_source_mirror_404_binary_fallback_ssrf_and_forge_binary_skip() {
    // 1. Forge raw-source resolver skips binary extensions & non-gist paths, resolves GitLab nested groups & Dockerfile.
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

    // 2. RFC 8288 Link header SSRF / cross-origin / HTTPS downgrade rejection.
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

    // 3. End-to-end loopback: 404 or binary PNG mirror transparently falls back to original HTML.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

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
                    "/broken-mirror" => {
                        let body = b"<html><head><title>Fallback Page</title></head><body><main><p>Original HTML survives 404 mirror.</p></main></body></html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nLink: </does-not-exist.md>; rel=\"alternate\"; type=\"text/markdown\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let mut out = hdr.into_bytes();
                        out.extend_from_slice(body);
                        out
                    }
                    "/binary-mirror" => {
                        let body = b"<html><head><title>Binary Mirror Fallback</title></head><body><main><p>Original HTML survives binary mirror.</p></main></body></html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nLink: </png-as-md.md>; rel=\"alternate\"; type=\"text/markdown\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let mut out = hdr.into_bytes();
                        out.extend_from_slice(body);
                        out
                    }
                    "/png-as-md.md" => http_response(
                        "200 OK",
                        "text/markdown; charset=utf-8",
                        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"not found"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Auto,
        ..Default::default()
    };

    let res404 = fetch_document(&ctx, &format!("{base}/broken-mirror"), &opts)
        .await
        .unwrap();
    assert_ne!(res404.strategy, "markdown_mirror");
    assert!(res404
        .content
        .contains("Original HTML survives 404 mirror."));

    let res_bin = fetch_document(&ctx, &format!("{base}/binary-mirror"), &opts)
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
    use pleb::fetch::fetch_staged_asset;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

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
                let resp = match path {
                    "/chart.png" => http_response(
                        "200 OK",
                        "image/png",
                        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                    ),
                    "/soft404.png" => http_response(
                        "200 OK",
                        "image/png",
                        b"<html><body>Not found</body></html>",
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();

    // 1. Valid PNG stages cleanly.
    let staged = fetch_staged_asset(
        &ctx,
        &format!("{base}/chart.png"),
        Some(&format!("{base}/article")),
        false,
    )
    .await
    .unwrap();
    assert_eq!(staged.status_code, 200);
    assert_eq!(staged.byte_count, 16);
    assert_eq!(staged.content_type.as_deref(), Some("image/png"));
    let staged_path = PathBuf::from(&staged.staged_path);
    assert!(staged_path.exists());
    assert!(staged_path.starts_with(state_dir.path().join("artifacts")));

    // 2. Disguised HTML-as-PNG soft-404 fails cleanly.
    let err = fetch_staged_asset(&ctx, &format!("{base}/soft404.png"), None, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disguised HTML"));

    // 3. 404 returns HttpError (exit 3).
    let err_404 = fetch_staged_asset(&ctx, &format!("{base}/nope.png"), None, false)
        .await
        .unwrap_err();
    assert!(matches!(err_404, FetchError::HttpError { status: 404, .. }));

    // 4. LRU eviction keeps protected file and removes older ones.
    let u2 = url::Url::parse(&format!("{base}/second.png")).unwrap();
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
        evict_artifacts_over_budget(&state_dir.path().join("artifacts"), 20, Some(&staged2.path))
            .unwrap();
    assert_eq!(evicted, 1);
    assert!(!staged_path.exists());
    assert!(staged2.path.exists());

    // 5. clear_state_dir removes artifacts/.
    clear_state_dir(state_dir.path()).unwrap();
    assert!(!state_dir.path().join("artifacts").exists());
}

#[test]
fn adversarial_artifact_staging_traversal_bom_html_magic_mismatch_and_perms() {
    use pleb::artifacts::stage_artifact;
    use pleb::extract::ResourceKind;

    let state_dir = TempStateDir::new();
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

    // 1. Path traversal + oversized stem stays confined inside `<state_dir>/artifacts/` with <= 40-char stem and 0o600 perms.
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
    assert_eq!(
        staged.path.parent().unwrap(),
        state_dir.path().join("artifacts")
    );
    let fname = staged.path.file_name().unwrap().to_str().unwrap();
    assert!(!fname.contains(".."));
    assert!(!fname.contains('/'));
    let (hash_part, rest) = fname.split_once('-').unwrap();
    assert_eq!(hash_part.len(), 16);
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

    // 2. UTF-8 BOM-prefixed uppercase <HTML> disguised as application/pdf is rejected.
    let pdf_url = url::Url::parse("https://docs.example.com/spec.pdf").unwrap();
    let bom_html = b"\xEF\xBB\xBF  \n<HTML><body>Access Denied</body></HTML>";
    assert!(
        stage_artifact(
            state_dir.path(),
            &pdf_url,
            Some("application/pdf"),
            bom_html,
            Some(ResourceKind::Document),
        )
        .is_err(),
        "BOM-prefixed HTML disguised as PDF must be rejected"
    );

    // 3. JPEG magic bytes claiming image/png must be rejected by magic validation.
    let jpeg = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    assert!(
        stage_artifact(
            state_dir.path(),
            &nasty_url,
            Some("image/png"),
            jpeg,
            Some(ResourceKind::Image),
        )
        .is_err(),
        "JPEG payload claiming image/png must be rejected"
    );

    // 4. application/octet-stream with %PDF- magic resolves to .pdf and application/pdf.
    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n";
    let octet_url = url::Url::parse("https://cdn.example.com/download?id=42").unwrap();
    let pdf_staged = stage_artifact(
        state_dir.path(),
        &octet_url,
        Some("application/octet-stream"),
        pdf_bytes,
        None,
    )
    .unwrap();
    assert_eq!(
        pdf_staged.path.extension().and_then(|e| e.to_str()),
        Some("pdf")
    );
    assert_eq!(pdf_staged.content_type.as_deref(), Some("application/pdf"));
}

async fn spawn_fetch_mock_cdp_server(html_body: &'static str, status_code: u16) -> String {
    use pleb::transport::cdp::ws::{accept_server, WsMessage as Message};
    use serde_json::{json, Value};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server(stream).await else {
                    return;
                };
                while let Ok(Some(Message::Text(text))) = ws.recv().await {
                    let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let id = val["id"].as_i64().unwrap_or(0);
                    let method = val["method"].as_str().unwrap_or("");
                    let sid = val["sessionId"].as_str().map(|s| s.to_string());

                    let send_frame =
                        |id_opt: Option<i64>, ev_method: Option<&str>, result: Value| {
                            let mut obj = serde_json::Map::new();
                            if let Some(i) = id_opt {
                                obj.insert("id".into(), json!(i));
                                obj.insert("result".into(), result);
                            } else if let Some(m) = ev_method {
                                obj.insert("method".into(), json!(m));
                                obj.insert("params".into(), result);
                            }
                            if let Some(ref s) = sid {
                                obj.insert("sessionId".into(), json!(s));
                            }
                            Message::Text(Value::Object(obj).to_string())
                        };

                    let replies = match method {
                        "Target.createTarget" => {
                            vec![send_frame(Some(id), None, json!({ "targetId": "tgt-f" }))]
                        }
                        "Target.attachToTarget" => {
                            vec![send_frame(Some(id), None, json!({ "sessionId": "sess-f" }))]
                        }
                        "Target.closeTarget" | "Page.enable" | "Network.enable"
                        | "Fetch.enable" => {
                            vec![send_frame(Some(id), None, json!({}))]
                        }
                        "Page.getFrameTree" => vec![send_frame(
                            Some(id),
                            None,
                            json!({ "frameTree": { "frame": { "id": "mf-f" } } }),
                        )],
                        "Page.navigate" => {
                            let nav_url = val["params"]["url"]
                                .as_str()
                                .unwrap_or("http://127.0.0.1/")
                                .to_string();
                            vec![
                                send_frame(
                                    None,
                                    Some("Network.responseReceived"),
                                    json!({
                                        "requestId": "req-f",
                                        "frameId": "mf-f",
                                        "type": "Document",
                                        "response": {
                                            "url": nav_url,
                                            "status": status_code,
                                            "headers": { "Content-Type": "text/html; charset=utf-8" }
                                        }
                                    }),
                                ),
                                send_frame(Some(id), None, json!({})),
                                send_frame(None, Some("Page.loadEventFired"), json!({})),
                            ]
                        }
                        "DOM.getDocument" => {
                            vec![send_frame(
                                Some(id),
                                None,
                                json!({ "root": { "nodeId": 3 } }),
                            )]
                        }
                        "DOM.getOuterHTML" => {
                            vec![send_frame(
                                Some(id),
                                None,
                                json!({ "outerHTML": html_body }),
                            )]
                        }
                        _ => {
                            let mut obj = json!({
                                "id": id,
                                "error": { "code": -32601, "message": "not found" }
                            });
                            if let Some(ref s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            vec![Message::Text(obj.to_string())]
                        }
                    };
                    for msg in replies {
                        if ws.send(msg).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    format!("ws://127.0.0.1:{}/devtools/browser", addr.port())
}

const UNMOUNTED_HTML: &[u8] = br#"<main><h1>Plans</h1>
    <div role="tablist">
        <button role="tab" aria-selected="true">Basic</button>
        <button role="tab" aria-selected="false" aria-controls="pro">Pro</button>
    </div>
    <p>Basic plan includes unlimited reading.</p></main>"#;

async fn spawn_escalation_origin_server() -> String {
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
                let resp = match path {
                    "/unmounted" => http_response("200 OK", "text/html", UNMOUNTED_HTML),
                    "/busy-tab" => http_response("200 OK", "text/html",
                        include_bytes!("corpus/frontier_busy_tab_report.html")),
                    "/sign-in-required" => http_response("200 OK", "text/html",
                        include_bytes!("corpus/frontier_login_before_shell.html")),
                    "/blocked-page" => http_response(
                        "403 Forbidden",
                        "text/html",
                        b"<html><body>Access Denied</body></html>",
                    ),
                    "/js-shell" => http_response(
                        "200 OK",
                        "text/html",
                        b"<html><head><title>App</title></head><body><div id=\"root\"></div><script>window.__APP__=1</script><noscript>Please enable JavaScript</noscript></body></html>",
                    ),
                    "/challenge" => http_response(
                        "403 Forbidden",
                        "text/html",
                        b"<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing... /cdn-cgi/challenge-platform/</body></html>",
                    ),
                    _ => http_response(
                        "200 OK",
                        "text/html",
                        b"<html><head><title>Origin</title></head><body><main>Plain HTML</main></body></html>",
                    ),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    format!("http://127.0.0.1:{}", addr.port())
}

#[tokio::test]
async fn fetch_cdp_render_escalation_challenge_proxy_and_batch() {
    let state_dir = TempStateDir::new();
    let origin = spawn_escalation_origin_server().await;
    let cdp_ws = spawn_fetch_mock_cdp_server(
        "<html><head><title>CDP Rendered</title></head><body><main><h1>CDP Content</h1><p>Hydrated article body with substantial text.</p></main></body></html>",
        200,
    )
    .await;

    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            cef_renderer_executable: Some(state_dir.path().join("no-cef-renderer")),
            cdp_url: Some(cdp_ws.clone()),
            cdp_timeout: Duration::from_secs(5),
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap(),
    );

    // 1. Direct RenderMode::Cdp returns CDP strategy without training Auto routing.
    let direct = fetch_document(
        &ctx,
        &format!("{origin}/plain"),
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

    let key = |path: &str| {
        pleb::policy::SiteCache::key(&url::Url::parse(&format!("{origin}/{path}")).unwrap())
    };
    assert!(ctx.site_cache.get(&key("plain")).is_none());
    let organic = fetch_document(
        &ctx,
        &format!("{origin}/blocked-page"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(organic.strategy, "cdp");
    assert!(organic.escalated);
    assert_eq!(
        ctx.site_cache.get(&key("blocked-page")).unwrap().strategy,
        "cdp"
    );
    assert!(ctx.site_cache.get(&key("plain")).is_none());
    // A sibling on the same segment now goes directly to CDP.
    let cached_hit = fetch_document(
        &ctx,
        &format!("{origin}/blocked-page/sibling"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(cached_hit.strategy, "cdp");
    assert!(!cached_hit.escalated);

    // 2. Cold RenderMode::Auto escalates on 403 Blocked and 200 JavaScriptShell when CDP is available.
    let make_cold_ctx = |dir: &Path| {
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.to_path_buf(),
            cef_renderer_executable: Some(dir.join("no-cef-renderer")),
            cdp_url: Some(cdp_ws.clone()),
            cdp_timeout: Duration::from_secs(5),
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap()
    };

    let blocked_dir = TempStateDir::new();
    let blocked_ctx = make_cold_ctx(blocked_dir.path());
    let blocked_esc = fetch_document(
        &blocked_ctx,
        &format!("{origin}/blocked-page"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(blocked_esc.strategy, "cdp");
    assert!(blocked_esc.escalated);

    let js_dir = TempStateDir::new();
    let js_ctx = make_cold_ctx(js_dir.path());
    let js_esc = fetch_document(
        &js_ctx,
        &format!("{origin}/js-shell"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(js_esc.strategy, "cdp");
    assert!(js_esc.escalated);

    // A plain HTTP 200 can contain a partial page. Do not certify absence
    // or teach a successful strategy until the requested panel is ready.
    let partial = fetch_document(
        &js_ctx,
        &format!("{origin}/busy-tab"),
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
    assert!(js_ctx.site_cache.get(&key("busy-tab")).is_none());
    let hydrated = fetch_document(
        &js_ctx,
        &format!("{origin}/busy-tab"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert!(hydrated.escalated && hydrated.content.contains("Hydrated article body"));
    assert_eq!(
        js_ctx.site_cache.get(&key("busy-tab")).unwrap().strategy,
        "cdp"
    );

    let wall = fetch_document(
        &js_ctx,
        &format!("{origin}/sign-in-required"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        wall.block_reason(),
        Some(pleb::policy::BlockReason::LoginWall)
    );
    assert!(js_ctx.site_cache.get(&key("sign-in-required")).is_none());

    // 3. Challenge fast-fail exits with FetchError::Challenge without bypassing via CDP.
    let chal_dir = TempStateDir::new();
    let chal_ctx = make_cold_ctx(chal_dir.path());
    let challenge_err = fetch_document(
        &chal_ctx,
        &format!("{origin}/challenge"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(challenge_err, FetchError::Challenge { .. }));
    assert_eq!(challenge_err.exit_code(), 2);

    // 4. Proxy blocks CDP explicitly and suppresses CDP in Auto.
    let proxy_state = TempStateDir::new();
    let proxy_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: proxy_state.path().to_path_buf(),
        cef_renderer_executable: Some(proxy_state.path().join("no-cef-renderer")),
        cdp_url: Some(cdp_ws.clone()),
        proxy: pleb::transport::ProxyPolicy::Explicit("http://127.0.0.1:18080".to_string()),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let proxy_err = fetch_document(
        &proxy_ctx,
        &format!("{origin}/plain"),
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
        Arc::clone(&ctx),
        vec![format!("{origin}/plain")],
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
    use pleb::transport::cdp::ws::{accept_server_with_headers, WsMessage as Message};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::Mutex;

    const ADVERSARIAL_CDP_HTML: &str = concat!(
        "<html><head><title>Dining</title></head><body>",
        "<main><h1>Dining Guide</h1>",
        "<p>Reserve safely without form chrome. Our kitchen serves seasonal tasting menus ",
        "every evening from five until ten, with vegetarian and gluten-free pairings ",
        "prepared fresh to order by our culinary team in the main dining room.</p>",
        "<p>Walk-in seating remains available at the chef counter throughout dinner service, ",
        "and private dining tables for celebrations can accommodate larger parties upon ",
        "advance request with forty-eight hours notice before your preferred date.</p>",
        "</main>",
        "</body></html>"
    );

    type LoggedHttpRequests = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

    let http_requests: LoggedHttpRequests = Arc::new(Mutex::new(Vec::new()));
    let http_log = Arc::clone(&http_requests);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = http_listener.accept().await else {
                break;
            };
            let log = Arc::clone(&http_log);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let mut lines = raw.lines();
                let req_line = lines.next().unwrap_or("");
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let mut headers = HashMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                log.lock().unwrap().push((path.clone(), headers));
                let resp = match path.as_str() {
                    "/robots.txt" => {
                        http_response("200 OK", "text/plain", b"User-agent: *\nAllow: /\n")
                    }
                    "/blocked" => http_response(
                        "403 Forbidden",
                        "text/html",
                        b"<html><body>Blocked Origin</body></html>",
                    ),
                    _ => http_response(
                        "200 OK",
                        "text/html",
                        b"<html><head><title>Plain</title></head><body><main>Plain Origin</main></body></html>",
                    ),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let ws_headers: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let nav_delay_ms = Arc::new(AtomicU64::new(0));
    let ws_headers_bg = Arc::clone(&ws_headers);
    let nav_delay_bg = Arc::clone(&nav_delay_ms);
    let cdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = cdp_listener.accept().await else {
                break;
            };
            let hdr_log = Arc::clone(&ws_headers_bg);
            let delay_ctl = Arc::clone(&nav_delay_bg);
            tokio::spawn(async move {
                let on_headers = |_uri: &str, headers: &HashMap<String, String>| {
                    hdr_log.lock().unwrap().push(headers.clone());
                    Ok(())
                };
                let Ok(mut ws) = accept_server_with_headers(stream, on_headers).await else {
                    return;
                };
                while let Ok(Some(Message::Text(text))) = ws.recv().await {
                    let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let id = val["id"].as_i64().unwrap_or(0);
                    let method = val["method"].as_str().unwrap_or("");
                    let sid = val["sessionId"].as_str().map(|s| s.to_string());
                    let send_frame =
                        |id_opt: Option<i64>, ev_method: Option<&str>, result: Value| {
                            let mut obj = serde_json::Map::new();
                            if let Some(i) = id_opt {
                                obj.insert("id".into(), json!(i));
                                obj.insert("result".into(), result);
                            } else if let Some(m) = ev_method {
                                obj.insert("method".into(), json!(m));
                                obj.insert("params".into(), result);
                            }
                            if let Some(ref s) = sid {
                                obj.insert("sessionId".into(), json!(s));
                            }
                            Message::Text(Value::Object(obj).to_string())
                        };

                    let replies = match method {
                        "Target.createTarget" => {
                            vec![send_frame(Some(id), None, json!({ "targetId": "tgt-adv" }))]
                        }
                        "Target.attachToTarget" => {
                            vec![send_frame(
                                Some(id),
                                None,
                                json!({ "sessionId": "sess-adv" }),
                            )]
                        }
                        "Target.closeTarget" | "Page.enable" | "Network.enable"
                        | "Fetch.enable" => {
                            vec![send_frame(Some(id), None, json!({}))]
                        }
                        "Page.getFrameTree" => vec![send_frame(
                            Some(id),
                            None,
                            json!({ "frameTree": { "frame": { "id": "mf-adv" } } }),
                        )],
                        "Page.navigate" => {
                            let ms = delay_ctl.load(Ordering::Relaxed);
                            if ms > 0 {
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                            }
                            let nav_url = val["params"]["url"]
                                .as_str()
                                .unwrap_or("http://127.0.0.1/")
                                .to_string();
                            vec![
                                send_frame(
                                    None,
                                    Some("Network.responseReceived"),
                                    json!({
                                        "requestId": "req-adv",
                                        "frameId": "mf-adv",
                                        "type": "Document",
                                        "response": {
                                            "url": nav_url,
                                            "status": 200,
                                            "headers": { "Content-Type": "text/html; charset=utf-8" }
                                        }
                                    }),
                                ),
                                send_frame(Some(id), None, json!({})),
                                send_frame(None, Some("Page.loadEventFired"), json!({})),
                            ]
                        }
                        "DOM.getDocument" => {
                            vec![send_frame(
                                Some(id),
                                None,
                                json!({ "root": { "nodeId": 9 } }),
                            )]
                        }
                        "DOM.getOuterHTML" => {
                            vec![send_frame(
                                Some(id),
                                None,
                                json!({ "outerHTML": ADVERSARIAL_CDP_HTML }),
                            )]
                        }
                        _ => {
                            let mut obj = json!({
                                "id": id,
                                "error": { "code": -32601, "message": "not found" }
                            });
                            if let Some(ref s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            vec![Message::Text(obj.to_string())]
                        }
                    };
                    for msg in replies {
                        if ws.send(msg).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let cdp_ws = format!("ws://127.0.0.1:{cdp_port}/devtools/browser");
    let origin = format!("http://127.0.0.1:{http_port}");
    let state_dir = TempStateDir::new();

    // Configure WBA credentials (file-backed, no global env mutation) and keep signing enabled.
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
        state_dir: state_dir.path().to_path_buf(),
        cef_renderer_executable: Some(state_dir.path().join("no-cef-renderer")),
        cdp_url: Some(cdp_ws.clone()),
        cdp_timeout: Duration::from_secs(5),
        no_web_bot_auth: false,
        ..Default::default()
    })
    .unwrap();

    // A. Direct CDP fetch renders content cleanly without signing CDP handshakes.
    let rendered = fetch_document(
        &ctx,
        &format!("{origin}/plain"),
        &FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(rendered.strategy, "cdp");
    assert!(rendered.content.contains("Dining Guide"));

    // B. Verify WBA never signs CDP handshakes, robots.txt fetches, or plaintext http:// origins.
    let _plain_ok = fetch_document(
        &ctx,
        &format!("{origin}/plain"),
        &FetchOptions {
            render: RenderMode::Cronet,
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for hdrs in ws_headers.lock().unwrap().iter() {
        for forbidden in ["signature", "signature-input", "signature-agent"] {
            assert!(
                !hdrs.contains_key(forbidden),
                "CDP WebSocket handshake leaked WBA header {forbidden}"
            );
        }
    }
    {
        let http_log_guard = http_requests.lock().unwrap();
        assert!(http_log_guard.iter().any(|(p, _)| p == "/robots.txt"));
        assert!(http_log_guard.iter().any(|(p, _)| p == "/plain"));
        for (path, hdrs) in http_log_guard.iter() {
            for forbidden in ["signature", "signature-input", "signature-agent"] {
                assert!(
                    !hdrs.contains_key(forbidden),
                    "plaintext http://{path} leaked WBA header {forbidden}"
                );
            }
        }
    }

    // D. A CDP timeout drops the learned browser. A `cef` hint yields to Markdown discovery, so
    // the network answers first and CDP is the escalation; a `cdp` hint makes CDP the first try.
    let timeout_dir = TempStateDir::new();
    let timeout_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: timeout_dir.path().to_path_buf(),
        cef_renderer_executable: Some(timeout_dir.path().join("no-cef-renderer")),
        cdp_url: Some(cdp_ws),
        cdp_timeout: Duration::from_millis(150),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    nav_delay_ms.store(500, Ordering::Relaxed);
    let key = pleb::policy::SiteCache::key(&url::Url::parse(&format!("{origin}/blocked")).unwrap());
    for hint in ["cef", "cdp"] {
        timeout_ctx.site_cache.record(&key, hint);
        let error = fetch_document(
            &timeout_ctx,
            &format!("{origin}/blocked"),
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
    use pleb::fetch::{sha256_hex, ContentOutcome};
    use pleb::transport::cdp::ws::{accept_server, WsMessage as Message};
    use serde_json::{json, Value};

    const UNHYDRATED_SHELL: &str = r#"<!doctype html><html><head><title>App</title></head><body><div id="root"></div><script src="/a.js"></script><script src="/b.js"></script><script src="/c.js"></script></body></html>"#;
    const MIRROR_MD: &str =
        "# Guide Mirror\n\nLossless markdown representation with [spec](./spec.md).\n";
    let long_prose = format!(
        "<!doctype html><html><head><title>Long Doc</title></head><body><main><h1>Long Doc</h1><p>{}</p></main></body></html>",
        "Structured verification paragraph explaining API version qualifiers and constraints. "
            .repeat(220)
    );
    let long_prose_srv = long_prose.clone();

    // 1. Local HTTP origin serving mirror, shell, long doc, resources, and broken child.
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{http_port}");
    let base_srv = base.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = http_listener.accept().await else {
                break;
            };
            let origin = base_srv.clone();
            let long_doc = long_prose_srv.clone();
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
                let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                    "/guide" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!(
                            r#"<!doctype html><html><head><title>Guide</title><link rel="alternate" type="text/markdown" href="{origin}/guide.md"></head><body><main><h1>Guide</h1><p>HTML body that is long enough to classify as complete without escalation. {}</p></main></body></html>"#,
                            "Detailed guide text. ".repeat(40)
                        )
                        .into_bytes(),
                    ),
                    "/guide.md" => ("200 OK", "text/markdown; charset=utf-8", MIRROR_MD.as_bytes().to_vec()),
                    "/shell" => ("200 OK", "text/html; charset=utf-8", UNHYDRATED_SHELL.as_bytes().to_vec()),
                    "/resources" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!(
                            r#"<!doctype html><html><head><title>Res</title></head><body><main><h1>Architecture</h1><figure><img src="{origin}/arch.png" width="800" height="400" alt="Architecture diagram"><figcaption>Pipeline Diagram</figcaption></figure><p>{}</p></main></body></html>"#,
                            "Substantial architecture narrative text. ".repeat(30)
                        )
                        .into_bytes(),
                    ),
                    "/arch.png" => (
                        "200 OK",
                        "image/png",
                        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec(),
                    ),
                    "/crawl-seed" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!(
                            r#"<!doctype html><html><head><title>Seed</title></head><body><main><h1>Seed</h1><p>{}</p><a href="{origin}/long-child">Long</a> <a href="{origin}/shell">Shell</a> <a href="{origin}/missing-child">Missing</a></main></body></html>"#,
                            "Seed page content explaining crawl structure. ".repeat(25)
                        )
                        .into_bytes(),
                    ),
                    "/long-child" => ("200 OK", "text/html; charset=utf-8", long_doc.into_bytes()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    // 2. Mock CDP server that returns an unhydrated JavaScript shell even after render.
    let cdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    let shell_url_srv = format!("{base}/shell");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = cdp_listener.accept().await else {
                break;
            };
            let shell_url = shell_url_srv.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server(stream).await else {
                    return;
                };
                while let Ok(Some(Message::Text(text))) = ws.recv().await {
                    let Ok(req) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let id = req.get("id").and_then(Value::as_u64);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let sid = req
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let frame = |fid: Option<u64>, m: Option<&str>, payload: Value| -> Message {
                        let mut obj = serde_json::Map::new();
                        if let Some(i) = fid {
                            obj.insert("id".into(), json!(i));
                            obj.insert("result".into(), payload);
                        } else if let Some(meth) = m {
                            obj.insert("method".into(), json!(meth));
                            obj.insert("params".into(), payload);
                        }
                        if let Some(ref s) = sid {
                            obj.insert("sessionId".into(), json!(s));
                        }
                        Message::Text(Value::Object(obj).to_string())
                    };
                    let replies = match method {
                        "Target.createTarget" => {
                            vec![frame(id, None, json!({ "targetId": "t-shell" }))]
                        }
                        "Target.attachToTarget" => {
                            vec![frame(id, None, json!({ "sessionId": "s-shell" }))]
                        }
                        "Target.closeTarget" | "Page.enable" | "DOM.enable" | "Network.enable"
                        | "Fetch.enable" => {
                            vec![frame(id, None, json!({}))]
                        }
                        "Page.getFrameTree" => vec![frame(
                            id,
                            None,
                            json!({ "frameTree": { "frame": { "id": "mf-shell" } } }),
                        )],
                        "Page.navigate" => vec![
                            frame(
                                None,
                                Some("Network.responseReceived"),
                                json!({
                                    "requestId": "req-shell",
                                    "frameId": "mf-shell",
                                    "type": "Document",
                                    "response": {
                                        "url": shell_url,
                                        "status": 200,
                                        "headers": { "Content-Type": "text/html; charset=utf-8" }
                                    }
                                }),
                            ),
                            frame(id, None, json!({ "frameId": "mf-shell" })),
                            frame(None, Some("Page.loadEventFired"), json!({})),
                        ],
                        "DOM.getDocument" => {
                            vec![frame(id, None, json!({ "root": { "nodeId": 1 } }))]
                        }
                        "DOM.getOuterHTML" => {
                            vec![frame(id, None, json!({ "outerHTML": UNHYDRATED_SHELL }))]
                        }
                        _ => {
                            let mut obj = json!({
                                "id": id,
                                "error": { "code": -32601, "message": "not found" }
                            });
                            if let Some(ref s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            vec![Message::Text(obj.to_string())]
                        }
                    };
                    for msg in replies {
                        if ws.send(msg).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    // A. Post-render unhydrated JavaScript shell must surface IncompleteShell + warning and NOT cache "cdp".
    let cdp_dir = TempStateDir::new();
    let cdp_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: cdp_dir.path().to_path_buf(),
        cef_renderer_executable: Some(cdp_dir.path().join("no-cef")),
        cdp_url: Some(format!("ws://127.0.0.1:{cdp_port}/devtools/browser")),
        cdp_timeout: Duration::from_secs(5),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let rendered_shell = fetch_document(
        &cdp_ctx,
        &format!("{base}/shell"),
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
    let shell_key =
        pleb::policy::SiteCache::key(&url::Url::parse(&format!("{base}/shell")).unwrap());
    assert!(
        cdp_ctx.site_cache.get(&shell_key).is_none(),
        "post-render unhydrated shell must not poison site_cache"
    );

    // B. Network-only unrendered shell must surface IncompleteShell and keep the learned browser.
    let net_dir = TempStateDir::new();
    let net_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: net_dir.path().to_path_buf(),
        cef_renderer_executable: Some(net_dir.path().join("no-cef")),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    net_ctx.site_cache.record(&shell_key, "cef");
    let net_shell = fetch_document(
        &net_ctx,
        &format!("{base}/shell"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(net_shell.content_outcome, ContentOutcome::IncompleteShell);
    assert!(net_shell.warning.is_some());
    assert!(
        net_ctx.site_cache.get(&shell_key).is_some(),
        "a shell the network could not complete must keep the learned browser"
    );

    // C. Markdown mirror records distinct representation_url and exact acquired_sha256 of mirror bytes.
    let mirror_out = fetch_document(&net_ctx, &format!("{base}/guide"), &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(mirror_out.strategy, "markdown_mirror");
    assert_eq!(mirror_out.final_url, format!("{base}/guide"));
    assert_eq!(
        mirror_out.representation_url.as_deref(),
        Some(format!("{base}/guide.md").as_str())
    );
    assert_eq!(mirror_out.content_outcome, ContentOutcome::Complete);
    assert_eq!(mirror_out.acquired_sha256, sha256_hex(MIRROR_MD.as_bytes()));

    // D. --stage-resources supports exact URL selection and warns on missing/drifted selectors.
    let by_url = fetch_document(
        &net_ctx,
        &format!("{base}/resources"),
        &FetchOptions {
            stage_resources: vec![format!("{base}/arch.png"), "r99".to_string()],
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
    let crawl_res = crawl(
        &net_ctx,
        &format!("{base}/crawl-seed"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 5,
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            respect_robots: false,
            path_filter: None,
            ..Default::default()
        },
    )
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
    use pleb::transport::cdp::ws::{accept_server, WsMessage as Message};
    use serde_json::{json, Value};

    // Cronet performs 1 internal retry (2 attempts total); direct reqwest performs 1 attempt.
    let primary_attempts: usize = if cfg!(feature = "cronet") { 2 } else { 1 };
    let recover_hits = Arc::new(AtomicUsize::new(0));
    let drop_always_hits = Arc::new(AtomicUsize::new(0));
    let akamai_cronet_hits = Arc::new(AtomicUsize::new(0));
    let akamai_auto_hits = Arc::new(AtomicUsize::new(0));
    let challenge_hits = Arc::new(AtomicUsize::new(0));
    let rate_limit_hits = Arc::new(AtomicUsize::new(0));
    let drop_escalate_hits = Arc::new(AtomicUsize::new(0));

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", http_listener.local_addr().unwrap());

    let recover_srv = Arc::clone(&recover_hits);
    let drop_always_srv = Arc::clone(&drop_always_hits);
    let akamai_cronet_srv = Arc::clone(&akamai_cronet_hits);
    let akamai_auto_srv = Arc::clone(&akamai_auto_hits);
    let challenge_srv = Arc::clone(&challenge_hits);
    let rate_limit_srv = Arc::clone(&rate_limit_hits);
    let drop_escalate_srv = Arc::clone(&drop_escalate_hits);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = http_listener.accept().await else {
                break;
            };
            let recover_c = Arc::clone(&recover_srv);
            let drop_always_c = Arc::clone(&drop_always_srv);
            let akamai_cronet_c = Arc::clone(&akamai_cronet_srv);
            let akamai_auto_c = Arc::clone(&akamai_auto_srv);
            let challenge_c = Arc::clone(&challenge_srv);
            let rate_limit_c = Arc::clone(&rate_limit_srv);
            let drop_escalate_c = Arc::clone(&drop_escalate_srv);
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
                match path {
                    "/recover-h1" => {
                        let hit = recover_c.fetch_add(1, Ordering::SeqCst);
                        if hit < primary_attempts {
                            drop(socket);
                            return;
                        }
                        let resp = http_response(
                            "200 OK",
                            "text/html; charset=utf-8",
                            b"<html><head><title>HTTP1 OK</title></head><body><main><p>Recovered via HTTP/1.1 fallback.</p></main></body></html>",
                        );
                        let _ = socket.write_all(&resp).await;
                    }
                    "/drop-always" => {
                        drop_always_c.fetch_add(1, Ordering::SeqCst);
                        drop(socket);
                    }
                    "/akamai-cronet-only" => {
                        let hit = akamai_cronet_c.fetch_add(1, Ordering::SeqCst);
                        if hit < primary_attempts {
                            drop(socket);
                            return;
                        }
                        let body = b"<html><head><title>Blocked</title></head><body>Access Denied</body></html>";
                        let hdr = format!(
                            "HTTP/1.1 403 Forbidden\r\nServer: AkamaiGHost\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    }
                    "/akamai-auto" => {
                        let hit = akamai_auto_c.fetch_add(1, Ordering::SeqCst);
                        if hit < primary_attempts {
                            drop(socket);
                            return;
                        }
                        let body = b"<html><head><title>Blocked</title></head><body>Access Denied</body></html>";
                        let hdr = format!(
                            "HTTP/1.1 403 Forbidden\r\nServer: AkamaiGHost\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    }
                    "/drop-escalate" => {
                        drop_escalate_c.fetch_add(1, Ordering::SeqCst);
                        drop(socket);
                    }
                    "/challenge-h1" => {
                        let hit = challenge_c.fetch_add(1, Ordering::SeqCst);
                        if hit >= primary_attempts {
                            let _ = socket
                                .write_all(b"HTTP/1.1 403 Forbidden\r\nCF-Mitigated: challenge\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
                    "/rate-limit-h1" => {
                        let hit = rate_limit_c.fetch_add(1, Ordering::SeqCst);
                        if hit < primary_attempts {
                            drop(socket);
                            return;
                        }
                        let body = b"<html><head><title>Too Many Requests</title></head><body>Slow down</body></html>";
                        let hdr = format!(
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    }
                    _ => {
                        let _ = socket
                            .write_all(&http_response("404 Not Found", "text/plain", b"missing"))
                            .await;
                    }
                }
            });
        }
    });

    // Mock CDP server tracking browser escalations.
    let cdp_hits = Arc::new(AtomicUsize::new(0));
    let cdp_hits_srv = Arc::clone(&cdp_hits);
    let cdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    let cdp_ws = format!("ws://127.0.0.1:{cdp_port}/devtools/browser");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = cdp_listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&cdp_hits_srv);
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server(stream).await else {
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                let mut nav_url = String::from("http://127.0.0.1/");
                while let Ok(Some(Message::Text(text))) = ws.recv().await {
                    let Ok(req) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let id = req.get("id").and_then(Value::as_u64);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let sid = req
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let frame = |fid: Option<u64>, m: Option<&str>, payload: Value| -> Message {
                        let mut obj = serde_json::Map::new();
                        if let Some(i) = fid {
                            obj.insert("id".into(), json!(i));
                            obj.insert("result".into(), payload);
                        } else if let Some(meth) = m {
                            obj.insert("method".into(), json!(meth));
                            obj.insert("params".into(), payload);
                        }
                        if let Some(ref s) = sid {
                            obj.insert("sessionId".into(), json!(s));
                        }
                        Message::Text(Value::Object(obj).to_string())
                    };
                    let replies = match method {
                        "Target.createTarget" => {
                            vec![frame(id, None, json!({ "targetId": "t-net" }))]
                        }
                        "Target.attachToTarget" => {
                            vec![frame(id, None, json!({ "sessionId": "s-net" }))]
                        }
                        "Target.closeTarget" | "Page.enable" | "DOM.enable" | "Network.enable"
                        | "Fetch.enable" => {
                            vec![frame(id, None, json!({}))]
                        }
                        "Page.getFrameTree" => vec![frame(
                            id,
                            None,
                            json!({ "frameTree": { "frame": { "id": "mf-net" } } }),
                        )],
                        "Page.navigate" => {
                            if let Some(u) = req
                                .get("params")
                                .and_then(|p| p.get("url"))
                                .and_then(Value::as_str)
                            {
                                nav_url = u.to_string();
                            }
                            vec![
                                frame(
                                    None,
                                    Some("Network.responseReceived"),
                                    json!({
                                        "requestId": "req-net",
                                        "frameId": "mf-net",
                                        "type": "Document",
                                        "response": {
                                            "url": nav_url,
                                            "status": 200,
                                            "headers": { "Content-Type": "text/html; charset=utf-8" }
                                        }
                                    }),
                                ),
                                frame(id, None, json!({ "frameId": "mf-net" })),
                                frame(None, Some("Page.loadEventFired"), json!({})),
                            ]
                        }
                        "DOM.getDocument" => {
                            vec![frame(id, None, json!({ "root": { "nodeId": 1 } }))]
                        }
                        "DOM.getOuterHTML" => vec![frame(
                            id,
                            None,
                            json!({
                                "outerHTML": "<!doctype html><html><head><title>CDP Recovered</title></head><body><main><h1>Recovered</h1><p>Browser escalation recovered after primary transport reset.</p></main></body></html>"
                            }),
                        )],
                        _ => {
                            let mut obj = json!({
                                "id": id,
                                "error": { "code": -32601, "message": "not found" }
                            });
                            if let Some(ref s) = sid {
                                obj["sessionId"] = json!(s);
                            }
                            vec![Message::Text(obj.to_string())]
                        }
                    };
                    for msg in replies {
                        if ws.send(msg).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let cronet_dir = TempStateDir::new();
    let cronet_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: cronet_dir.path().to_path_buf(),
        cef_renderer_executable: Some(cronet_dir.path().join("no-cef")),
        timeout: Duration::from_secs(5),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let cronet_opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    // 1. Bounded 1x HTTP/1.1 fallback recovers after primary exhausts retries.
    let recovered = fetch_document(&cronet_ctx, &format!("{base}/recover-h1"), &cronet_opts)
        .await
        .expect("HTTP/1.1 fallback should recover after repeated primary resets");
    assert_eq!(recovered.status_code, 200);
    assert_eq!(recovered.strategy, "http1");
    assert!(recovered.escalated);
    assert!(recovered
        .content
        .contains("Recovered via HTTP/1.1 fallback."));
    assert_eq!(
        recover_hits.load(Ordering::SeqCst),
        primary_attempts + 1,
        "expected primary attempts plus exactly one HTTP/1.1 fallback attempt"
    );

    // 2. Persistent drops obey the 1x fallback guard and fail with FetchError::Transport.
    let drop_err = fetch_document(&cronet_ctx, &format!("{base}/drop-always"), &cronet_opts)
        .await
        .unwrap_err();
    assert!(matches!(drop_err, FetchError::Transport(_)));
    assert_eq!(drop_err.exit_code(), 7);
    assert_eq!(
        drop_always_hits.load(Ordering::SeqCst),
        primary_attempts + 1
    );

    // 3. Under RenderMode::Cronet (no escalation), a Cronet network reset whose reqwest h1
    //    fallback gets AkamaiGHost 403 preserves the primary Cronet TransportError.
    let akamai_cronet_err = fetch_document(
        &cronet_ctx,
        &format!("{base}/akamai-cronet-only"),
        &cronet_opts,
    )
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
    assert_eq!(
        akamai_cronet_hits.load(Ordering::SeqCst),
        primary_attempts + 1
    );

    let challenge = fetch_document(&cronet_ctx, &format!("{base}/challenge-h1"), &cronet_opts)
        .await
        .unwrap_err();
    assert_eq!(challenge.exit_code(), 2);
    assert!(matches!(
        challenge,
        FetchError::Challenge { status: 403, .. }
    ));
    assert_eq!(challenge_hits.load(Ordering::SeqCst), primary_attempts + 1);

    let rate_limit = fetch_document(&cronet_ctx, &format!("{base}/rate-limit-h1"), &cronet_opts)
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
    assert_eq!(rate_limit_hits.load(Ordering::SeqCst), primary_attempts + 1);

    // 4. Inverse false-positive guard: non-retryable Network error (connection refused)
    //    must NOT invoke browser escalation.
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let auto_dir_refused = TempStateDir::new();
    let auto_ctx_refused = RuntimeContext::new(RuntimeConfig {
        state_dir: auto_dir_refused.path().to_path_buf(),
        cef_renderer_executable: Some(auto_dir_refused.path().join("no-cef")),
        cdp_url: Some(cdp_ws.clone()),
        cdp_timeout: Duration::from_secs(5),
        timeout: Duration::from_secs(5),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let refused_err = fetch_document(
        &auto_ctx_refused,
        &format!("http://{closed_addr}/"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused_err, FetchError::Transport(_)));
    assert_eq!(
        cdp_hits.load(Ordering::SeqCst),
        0,
        "connection refused must not escalate to browser renderer"
    );

    // 5. RenderMode::Auto escalates to browser when primary resets and h1 gets Akamai 403.
    let auto_dir_akamai = TempStateDir::new();
    let auto_ctx_akamai = RuntimeContext::new(RuntimeConfig {
        state_dir: auto_dir_akamai.path().to_path_buf(),
        cef_renderer_executable: Some(auto_dir_akamai.path().join("no-cef")),
        cdp_url: Some(cdp_ws.clone()),
        cdp_timeout: Duration::from_secs(5),
        timeout: Duration::from_secs(5),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let akamai_recovered = fetch_document(
        &auto_ctx_akamai,
        &format!("{base}/akamai-auto"),
        &FetchOptions::default(),
    )
    .await
    .expect("Auto mode should escalate to CDP after Cronet reset + Akamai h1 403");
    assert_eq!(akamai_recovered.strategy, "cdp");
    assert!(akamai_recovered.escalated);
    assert!(akamai_recovered
        .content
        .contains("Browser escalation recovered"));
    assert_eq!(
        akamai_auto_hits.load(Ordering::SeqCst),
        primary_attempts + 1
    );
    assert_eq!(cdp_hits.load(Ordering::SeqCst), 1);

    // 6. RenderMode::Auto escalates to browser when both primary and HTTP/1.1 fallback drop.
    let auto_dir_drop = TempStateDir::new();
    let auto_ctx_drop = RuntimeContext::new(RuntimeConfig {
        state_dir: auto_dir_drop.path().to_path_buf(),
        cef_renderer_executable: Some(auto_dir_drop.path().join("no-cef")),
        cdp_url: Some(cdp_ws),
        cdp_timeout: Duration::from_secs(5),
        timeout: Duration::from_secs(5),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let drop_recovered = fetch_document(
        &auto_ctx_drop,
        &format!("{base}/drop-escalate"),
        &FetchOptions::default(),
    )
    .await
    .expect("Auto mode should escalate to CDP when both primary and HTTP/1.1 drop");
    assert_eq!(drop_recovered.strategy, "cdp");
    assert!(drop_recovered.escalated);
    assert!(drop_recovered
        .content
        .contains("Browser escalation recovered"));
    assert_eq!(
        drop_escalate_hits.load(Ordering::SeqCst),
        primary_attempts + 1
    );
    assert_eq!(cdp_hits.load(Ordering::SeqCst), 2);
}

struct MultiPageDocsFixture {
    seed_url: String,
    canonical_base: String,
    origin_hits: Arc<AtomicUsize>,
    pdf_hits: Arc<AtomicUsize>,
    csv_hits: Arc<AtomicUsize>,
    completed_aliases: Arc<std::sync::Mutex<Vec<String>>>,
}

async fn spawn_multipage_docs_fixture(invert_delays: bool) -> MultiPageDocsFixture {
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let pdf_hits = Arc::new(AtomicUsize::new(0));
    let csv_hits = Arc::new(AtomicUsize::new(0));
    let completed_aliases = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server_completions = Arc::clone(&completed_aliases);

    let canonical_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let canonical_base = format!("http://{}", canonical_listener.local_addr().unwrap());
    let canonical_base_srv = canonical_base.clone();
    let origin_hits_srv = Arc::clone(&origin_hits);
    let pdf_hits_srv = Arc::clone(&pdf_hits);
    let csv_hits_srv = Arc::clone(&csv_hits);

    // Construct a >11 KiB multi-section HTML doc with late evidence past the 10 KiB default cap.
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

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = canonical_listener.accept().await else {
                break;
            };
            let base = canonical_base_srv.clone();
            let hits = Arc::clone(&origin_hits_srv);
            let pdf_c = Arc::clone(&pdf_hits_srv);
            let csv_c = Arc::clone(&csv_hits_srv);
            let long_doc = Arc::clone(&long_sections);
            let completions = Arc::clone(&server_completions);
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
                hits.fetch_add(1, Ordering::SeqCst);

                let delay_ms = match (path, invert_delays) {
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
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }

                let resp = match path {
                    "/robots.txt" => http_response(
                        "200 OK",
                        "text/plain",
                        format!(
                            "User-agent: *\nDisallow: /docs/private\nSitemap: {base}/sitemap.xml\n"
                        )
                        .as_bytes(),
                    ),
                    "/sitemap.xml" => http_response(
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
                    "/docs/index" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Docs Index</title></head><body><main>\
                          <h1>Documentation Index</h1>\
                          <a href=\"/docs/alias-one\">Legacy Rate Limit Path</a>\
                          <a href=\"/docs/alias-two?utm_source=nav\">Alternate Rate Limit Path</a>\
                          <a href=\"/docs/dataset?view=prod\">Prod Dataset</a>\
                          <a href=\"/docs/dataset/?view=prod&amp;utm_medium=banner\">Prod Dataset Duplicate</a>\
                          <a href=\"/docs/dataset?view=staging\">Staging Dataset</a>\
                          <a href=\"/docs/broken-404\">Broken 404</a>\
                          <a href=\"/docs/broken-500\">Broken 500</a>\
                          <a href=\"/docs/spec.pdf\">API Spec PDF</a>\
                          <a href=\"/docs/metrics.csv\">Latency CSV</a>\
                          <a href=\"/docs/private\">Private Guide</a>\
                          <a href=\"https://external.example.com/outside\">External</a>\
                          </main></body></html>",
                    ),
                    "/docs/alias-one" | "/docs/alias-two" => format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: {base}/docs/rate-limits\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .into_bytes(),
                    "/docs/rate-limits" => {
                        http_response("200 OK", "text/html; charset=utf-8", long_doc.as_bytes())
                    }
                    "/docs/dataset?view=prod" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Prod Dataset</title></head><body><main><p>Prod cluster throughput: 9100 rps.</p></main></body></html>",
                    ),
                    "/docs/dataset?view=staging" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Staging Dataset</title></head><body><main><p>Staging cluster throughput: 1200 rps.</p></main></body></html>",
                    ),
                    "/docs/sitemap-only" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>Sitemap Page</title></head><body><main><p>Discovered from sitemap.</p></main></body></html>",
                    ),
                    "/docs/spec.pdf" => {
                        pdf_c.fetch_add(1, Ordering::SeqCst);
                        http_response("200 OK", "application/pdf", b"%PDF-1.4\n%%EOF\n")
                    }
                    "/docs/metrics.csv" => {
                        csv_c.fetch_add(1, Ordering::SeqCst);
                        http_response("200 OK", "text/csv", b"region,p99_ms\nus-west,42\n")
                    }
                    "/docs/broken-500" => {
                        http_response("500 Internal Server Error", "text/plain", b"server error")
                    }
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                let completed = socket.write_all(&resp).await.is_ok();
                if completed && matches!(path, "/docs/alias-one" | "/docs/alias-two") {
                    completions.lock().unwrap().push(path.to_string());
                }
            });
        }
    });

    // Legacy seed origin redirects /start -> canonical_base/docs/index.
    let seed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed_base = format!("http://{}", seed_listener.local_addr().unwrap());
    let redirect_target = format!("{canonical_base}/docs/index");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = seed_listener.accept().await else {
                break;
            };
            let loc = redirect_target.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 301 Moved Permanently\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    MultiPageDocsFixture {
        seed_url: format!("{seed_base}/start"),
        canonical_base,
        origin_hits,
        pdf_hits,
        csv_hits,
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
            let ctx = RuntimeContext::new(RuntimeConfig {
                state_dir: state_dir.path().to_path_buf(),
                timeout: Duration::from_secs(5),
                cef_timeout: Duration::from_secs(5),
                no_web_bot_auth: true,
                ..Default::default()
            })
            .unwrap();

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

    // Zero PDF or CSV body downloads during inventory crawl + map.
    assert_eq!(normal.pdf_hits.load(Ordering::SeqCst), 0);
    assert_eq!(normal.csv_hits.load(Ordering::SeqCst), 0);
    assert_eq!(inverted.pdf_hits.load(Ordering::SeqCst), 0);
    assert_eq!(inverted.csv_hits.load(Ordering::SeqCst), 0);
    assert!(normal.origin_hits.load(Ordering::SeqCst) > 0);

    // Crawl adopts canonical origin, deduplicates duplicate child aliases, preserves query-bearing
    // datasets, records typed failures, and inventories PDF/CSV leaves without downloading them.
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
            format!("{canon}/docs/alias-two"),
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

    // Map adopts canonical seed origin, tracks sitemaps separately, and inventories PDF/CSV leaves without an HTML fallback.
    assert_eq!(map_a.seed_final_origin.as_deref(), Some(canon.as_str()));
    assert_eq!(map_a.from_sitemap, 1);
    assert_eq!(map_a.sitemaps_fetched, 1);
    assert_eq!(map_a.stop_reason, TraversalStopReason::FrontierExhausted);
    assert_eq!(
        map_a.urls,
        vec![
            format!("{canon}/docs/index"),
            format!("{canon}/docs/sitemap-only"),
        ]
    );
    assert!(map_a.failed_pages.is_empty());
    assert_eq!(map_a.pages_attempted, 1);
    assert_eq!(map_a.document_leaves.len(), 2);
    assert_eq!(map_a.document_leaves[0].kind, DocumentLeafKind::Pdf);
    assert_eq!(map_a.document_leaves[1].kind, DocumentLeafKind::Csv);

    // Delay-inversion determinism: strip host port differences and assert identical crawl & map results.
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
        crawl_sig(&crawl_b, &inverted.canonical_base),
        "inverting child response delays must yield identical CrawlResult ordering and counters"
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
        map_sig(&map_b, &inverted.canonical_base),
        "inverting child response delays must yield identical MapResult ordering and counters"
    );
}

#[tokio::test]
async fn wave2_attempt_discovery_output_and_result_budgets() {
    let hit_counter = Arc::new(AtomicUsize::new(0));
    let hit_srv = Arc::clone(&hit_counter);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hit_srv);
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
                hits.fetch_add(1, Ordering::SeqCst);
                let resp = match path {
                    "/failing-hub" => {
                        let mut html = String::from("<html><head><title>Hub</title></head><body><main>");
                        for i in 1..=20 {
                            html.push_str(&format!("<a href=\"/bad-{i:02}\">Bad {i}</a>"));
                        }
                        html.push_str("</main></body></html>");
                        http_response("200 OK", "text/html; charset=utf-8", html.as_bytes())
                    }
                    "/ok-hub" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><head><title>OK Hub</title></head><body><main>\
                          <a href=\"/ok-1\">One</a><a href=\"/ok-2\">Two</a>\
                          <a href=\"/ok-3\">Three</a><a href=\"/ok-4\">Four</a>\
                          </main></body></html>",
                    ),
                    "/boundary" => http_response("200 OK", "text/html", b"<main><p>Boundary seed evidence.</p><a href='/large'>Large</a><a href='/ok-2'>Sibling</a></main>"),
                    "/large" => http_response("200 OK", "text/html", format!("<main><p>{}</p></main>", "Boundary child evidence. ".repeat(500)).as_bytes()),
                    "/ok-1" | "/ok-2" | "/ok-3" | "/ok-4" => http_response(
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!(
                            "<html><head><title>{path}</title></head><body><main><p>{}</p></main></body></html>",
                            "Deterministic body content for budget testing. ".repeat(10)
                        )
                        .as_bytes(),
                    ),
                    _ => http_response("404 Not Found", "text/plain", b"not found"),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();

    // 1. Seed linking to 20 failing children under max_attempts = 4 (crawl).
    hit_counter.store(0, Ordering::SeqCst);
    let crawl_attempt_cap = crawl(
        &ctx,
        &format!("{base}/failing-hub"),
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
    assert_eq!(hit_counter.load(Ordering::SeqCst), 4);
    assert_eq!(crawl_attempt_cap.remaining_frontier, 17);
    assert_eq!(
        crawl_attempt_cap.stop_reason,
        TraversalStopReason::AttemptLimitReached
    );

    // 2. Seed linking to 20 failing children under max_attempts = 4 (map).
    hit_counter.store(0, Ordering::SeqCst);
    let map_attempt_cap = map(
        &ctx,
        &format!("{base}/failing-hub"),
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
    assert_eq!(hit_counter.load(Ordering::SeqCst), 4);
    assert_eq!(map_attempt_cap.failed_pages.len(), 3);
    assert_eq!(
        map_attempt_cap.stop_reason,
        TraversalStopReason::AttemptLimitReached
    );

    // 3. ResultLimitReached on crawl and map.
    let crawl_res_cap = crawl(
        &ctx,
        &format!("{base}/ok-hub"),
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
        &format!("{base}/ok-hub"),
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

    // 4. DiscoveryLimitReached on crawl.
    let crawl_disc_cap = crawl(
        &ctx,
        &format!("{base}/ok-hub"),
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

    // 5. OutputBudgetReached enforces strict aggregate output_bytes <= max_output_bytes.
    let crawl_out_cap = crawl(
        &ctx,
        &format!("{base}/ok-hub"),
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
        &format!("{base}/boundary"),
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
    let foreign_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign_base = format!("http://{}", foreign_listener.local_addr().unwrap());
    let foreign_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&foreign_hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = foreign_listener.accept().await else {
                break;
            };
            hits.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    b"<html><body><main><a href=\"/stolen\">Stolen</a></main></body></html>",
                );
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let seed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed_port = seed_listener.local_addr().unwrap().port();
    let seed_base = format!("http://localhost:{seed_port}");
    let redirect_target = format!("{foreign_base}/landing");
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let denied = Arc::new(AtomicUsize::new(0));
    let denied_hits = denied.clone();
    let sitemap_redirect = format!(
        "http://localhost:{}/sitemap.xml",
        foreign_base.rsplit(':').next().unwrap()
    );
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = seed_listener.accept().await else {
                break;
            };
            let loc = redirect_target.clone();
            let sitemap_redirect = sitemap_redirect.clone();
            let denied = denied_hits.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let read = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let response = match path {
                    "/uv/sitemap.xml" => {
                        let index = format!(
                            "<sitemapindex>\
                             <sitemap><loc>{sitemap_redirect}</loc></sitemap>\
                             <sitemap><loc>http://localhost:{seed_port}/private/child.xml</loc></sitemap>\
                             <sitemap><loc>http://localhost:{seed_port}/uv/redir.xml</loc></sitemap>\
                             <sitemap><loc>http://localhost:{seed_port}/sitemap-redirect</loc></sitemap>\
                             </sitemapindex>"
                        );
                        http_response("200 OK", "application/xml", index.as_bytes())
                    }
                    "/uv/redir.xml" => b"HTTP/1.1 302 Found\r\nLocation: /private/index.xml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    "/private/child.xml" | "/private/index.xml" => {
                        denied.fetch_add(1, Ordering::SeqCst);
                        http_response("200 OK", "application/xml", b"<urlset/>")
                    }
                    "/sitemap-seed" | "/uv/seed" => http_response(
                        "200 OK",
                        "text/html",
                        b"<main>Authenticated sitemap seed</main>",
                    ),
                    "/robots.txt" => http_response("200 OK", "text/plain", b"User-agent: *\nDisallow: /private/\n"),
                    _ => {
                        let target = match path {
                            "/sitemap.xml" => "/sitemap-redirect",
                            "/sitemap-redirect" => &sitemap_redirect,
                            _ => &loc,
                        };
                        format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
                    }
                };
                let _ = socket.write_all(&response).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let pin = pleb::auth::storage_state::CookieDomainPin::parse("localhost").unwrap();
    let jar = pleb::auth::storage_state::PinnedCookieJar::from_json_bytes(
        br#"{"cookies":[{"name":"sid","value":"secret-tok","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
        pin,
    )
    .unwrap();

    let ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state_dir.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            no_web_bot_auth: true,
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();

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
    let subpath = map(&ctx, &format!("{seed_base}/uv/seed"), MapOptions::default())
        .await
        .unwrap();
    assert_eq!(subpath.sitemaps_fetched, 1);
    let anonymous_state = TempStateDir::new();
    let anonymous = RuntimeContext::new(RuntimeConfig {
        state_dir: anonymous_state.path().to_owned(),
        use_daemon: false,
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let subpath = map(
        &anonymous,
        &format!("{seed_base}/uv/seed"),
        MapOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(subpath.sitemaps_fetched, 1);
    assert_eq!(denied.load(Ordering::SeqCst), 0);
    assert_eq!(foreign_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn traversal_checks_final_child_urls_and_bounds_leaf_inventory() {
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign_url = format!("http://{}/docs/landing", foreign.local_addr().unwrap());
    let foreign_server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = foreign.accept().await {
            let mut request = [0; 2048];
            let _ = socket.read(&mut request).await.unwrap();
            let _ = socket
                .write_all(&http_response(
                    "200 OK",
                    "text/html",
                    b"<main>Foreign content</main>",
                ))
                .await;
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sitemap_base = base.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let foreign_url = foreign_url.clone();
            let base = sitemap_base.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let path = request.split_ascii_whitespace().nth(1).unwrap_or("");
                let redirect = |location: &str| {
                    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
                };
                let html = |body: &str| http_response("200 OK", "text/html", body.as_bytes());
                let response = match path {
                    "/docs/" => html("<main><a href='/docs/child-origin'>Origin</a><a href='/docs/child-path'>Path</a><a href='/docs/child-leaf'>Leaf</a><a href='/docs/child-static'>Static</a></main>"),
                    "/docs/child-origin" => redirect(&foreign_url),
                    "/docs/child-path" => redirect("/outside"),
                    "/docs/child-leaf" => redirect("/docs/report.pdf"),
                    "/docs/child-static" => redirect("/docs/logo.png"),
                    "/outside" | "/docs/report.pdf" | "/docs/logo.png" => html("<main>Redirected evidence</main>"),
                    "/leaves" => html(&format!("<main>{}</main>", (0..160).map(|index| format!("<a href='/leaf-{index}.pdf?query={}'>PDF {index}</a>", "x".repeat(800))).collect::<String>())),
                    "/seed" => html("<main><a href='/guide'>Guide</a></main>"),
                    "/linkless" => html("<main>Linkless seed evidence</main>"),
                    "/guide" => html("<main><a href='/api'>API</a></main>"),
                    "/api" => html("<main>Endpoint evidence</main>"),
                    "/sitemap.xml" => http_response("200 OK", "application/xml",
                        format!("<urlset><url><loc>{base}/linkless</loc></url><url><loc>{base}/guide#top</loc></url>{}</urlset>", (0..250).map(|i| format!("<url><loc>{base}/docs/{i}#section</loc></url>")).collect::<String>()).as_bytes()),
                    _ => http_response("404 Not Found", "text/plain", b"missing"),
                };
                socket.write_all(&response).await.unwrap();
            });
        }
    });
    let dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        use_daemon: false,
        allow_local_page_cache_for_tests: true,
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();

    for _ in 0..2 {
        let result = crawl(
            &ctx,
            &format!("{base}/docs/"),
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
            format!("{base}/docs/report.pdf")
        );
    }

    let result = crawl(
        &ctx,
        &format!("{base}/leaves"),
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
        &format!("{base}/seed#start"),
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
        .all(|url| url.starts_with(&format!("{base}/docs/")) && !url.contains('#')));
    assert_eq!(filtered.sitemap_total_matching, Some(250));
    assert!(pleb::crawl::format_map_output(&filtered, "localhost").contains("100 of 250"));
    let html_only = map(
        &ctx,
        &format!("{base}/seed"),
        MapOptions {
            use_sitemap: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(html_only.urls.contains(&format!("{base}/api")));
    let mapped = map(
        &ctx,
        &format!("{base}/seed"),
        MapOptions {
            limit: 500,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(mapped.pages_attempted, 1);
    assert!(mapped.urls.contains(&format!("{base}/guide")));
    let limited = map(
        &ctx,
        &format!("{base}/linkless"),
        MapOptions {
            limit: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        limited.urls,
        [format!("{base}/guide"), format!("{base}/linkless")]
    );
    let leaves = map(
        &ctx,
        &format!("{base}/leaves"),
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

    server.abort();
    foreign_server.abort();
}

const PROJECTION_HTML: &str = "<!doctype html><html><body><main><h1>Guide</h1><h2>Setup</h2><p>Install the client.</p><img width='900' height='450' src='/arch.png' alt='Architecture diagram'><p><a href='/manual.pdf'>Download the manual</a></p><h2>PrivateHeading</h2><p>Other information.</p></main></body></html>";
const PROJECTION_MIRROR: &str = "# Guide\n\n## Setup\n\nInstall from the accepted mirror.";

async fn spawn_projection_server() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>)
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let total = Arc::new(AtomicUsize::new(0));
    let assets = Arc::new(AtomicUsize::new(0));
    let conditional = Arc::new(AtomicUsize::new(0));
    let counters = (
        Arc::clone(&total),
        Arc::clone(&assets),
        Arc::clone(&conditional),
    );
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (total, assets, conditional) = counters.clone();
            tokio::spawn(async move {
                let mut bytes = [0; 4096];
                let size = socket.read(&mut bytes).await.unwrap();
                if size == 0 {
                    return;
                }
                total.fetch_add(1, Ordering::SeqCst);
                let request = String::from_utf8_lossy(&bytes[..size]);
                let route = request.split_whitespace().nth(1).unwrap();
                let revalidate = request
                    .lines()
                    .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                let response = match route.split('?').next().unwrap() {
                    "/stale" | "/stale-controls" if revalidate => {
                        conditional.fetch_add(1, Ordering::SeqCst);
                        b"HTTP/1.1 304 Not Modified\r\nETag: \"digest-v1\"\r\nCache-Control: public, max-age=120\r\nConnection: close\r\n\r\n".to_vec()
                    }
                    "/controls" | "/stale-controls" => {
                        let body="<main><button aria-expanded=false aria-controls=details>Details</button><div id=details hidden>Hidden panel text</div></main>";
                        let control=if route=="/controls" {"max-age=120"} else {"no-cache"};
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: {control}\r\nETag: \"digest-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).into_bytes()
                    }
                    "/learn" if total.load(Ordering::SeqCst)==1 => http_response("200 OK","text/html",br#"<div id="root"></div><noscript>Please enable JavaScript</noscript>"#),
                    "/alternate" | "/learn" => {
                        let body=r#"<link rel="alternate" type="text/markdown" href="/mirror.md"><main>Literal pricing details</main>"#;
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).into_bytes()
                    }
                    "/document" | "/stale" | "/with-mirror" => {
                        let extra = match route.split('?').next().unwrap() {
                            "/stale" => "Cache-Control: no-cache\r\nETag: \"digest-v1\"\r\n",
                            "/with-mirror" => "Cache-Control: public, max-age=120\r\nLink: </mirror.md>; rel=\"alternate\"; type=\"text/markdown\"\r\n",
                            _ => "Cache-Control: public, max-age=120\r\n",
                        };
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{PROJECTION_HTML}", PROJECTION_HTML.len()).into_bytes()
                    }
                    "/mirror.md" => http_response("200 OK", "text/markdown", PROJECTION_MIRROR.as_bytes()),
                    "/digest.pdf" => http_response("200 OK", "application/pdf", b"%PDF-1.7\n"),
                    "/openapi.json" => http_response("200 OK", "application/json", br#"{"openapi":"3.1.0","paths":{"/visible":{"get":{"summary":"Keep this operation"}},"/PrivateJsonKey":{"get":{}}}}"#),
                    "/arch.png" | "/manual.pdf" => {
                        assets.fetch_add(1, Ordering::SeqCst);
                        http_response("404 Not Found", "text/plain", b"asset unexpectedly fetched")
                    }
                    _ => http_response("404 Not Found", "text/plain", b"not found"),
                };
                socket.write_all(&response).await.unwrap();
            });
        }
    });
    (base, total, assets, conditional)
}

#[cfg(unix)]
#[tokio::test]
async fn organic_cef_learning_respects_discovery_evidence_on_miss() {
    use pleb::policy::{
        page_cache::{now_unix_secs, AcceptClass},
        PageCacheKey, PageCacheLookup, SiteCache,
    };
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    for source in [SourceMode::Literal, SourceMode::Auto] {
        let state = TempStateDir::new();
        let renderer = mock_renderer_context(&state, true);
        let ctx = RuntimeContext::new(RuntimeConfig {
            allow_local_page_cache_for_tests: true,
            use_daemon: false,
            ..renderer.config.clone()
        })
        .unwrap();
        let (base, requests, ..) = spawn_projection_server().await;
        let url = format!("{base}/learn");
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
            assert_eq!(requests.load(Ordering::SeqCst), 1);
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
        // The network answered the second source mode, so its hint is gone.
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
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let (base, ..) = spawn_projection_server().await;
    let url = format!("{base}/alternate");
    let state = TempStateDir::new();
    let renderer = challenge_renderer_context(&state);
    let ctx = RuntimeContext::new(RuntimeConfig {
        allow_local_page_cache_for_tests: true,
        use_daemon: false,
        ..renderer.config.clone()
    })
    .unwrap();
    assert!(ctx.cef.is_available());
    let key = pleb::policy::SiteCache::key(&url.parse().unwrap());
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
        assert!(!state.path().join("spawned").exists());
    }
}

fn projection_context(state: &TempStateDir) -> RuntimeContext {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        pdf_worker_executable: Some(state.path().join("missing-pdf-worker")),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn wave14_filtered_resources_precede_manifest_cues_and_explicit_staging() {
    use pleb::arguments::Surface;
    use pleb::extract::ResourceKind;
    use pleb::policy::ResourcePolicy;
    let (base, _, assets, _) = spawn_projection_server().await;
    let state = TempStateDir::new();
    let ctx = projection_context(&state);
    let url = format!("{base}/document");
    let options = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Literal,
        ..Default::default()
    };
    let all = fetch_document(&ctx, &url, &options).await.unwrap();
    let expected = all
        .resources
        .iter()
        .find(|resource| resource.kind == ResourceKind::Document)
        .unwrap();
    let discarded = all
        .resources
        .iter()
        .find(|resource| resource.kind == ResourceKind::Diagram)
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
    use std::os::unix::fs::PermissionsExt;
    let (base, _, _, _) = spawn_projection_server().await;
    let state = TempStateDir::new();
    let storage = state.path().join("storage.json");
    std::fs::write(&storage, br#"{"cookies":[{"name":"sid","value":"fixture","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#).unwrap();
    std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o600)).unwrap();
    let query = "confidentialidentifier";
    for json in [false, true] {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"));
        command
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env_remove("PLEB_CDP_URL");
        common::scrub_proxy_env_tokio(&mut command);
        command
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
            .arg(format!("{base}/document"));
        if json {
            command.arg("--json");
        }
        let output = command.output().await.unwrap();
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
    let (base, _, _, _) = spawn_projection_server().await;
    let state = TempStateDir::new();
    let jar = PinnedCookieJar::from_json_bytes(
        br#"{"cookies":[{"name":"sid","value":"fixture","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
        CookieDomainPin::parse("localhost").unwrap(),
    ).unwrap();
    let ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();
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
    let (base, _, _, conditional) = spawn_projection_server().await;
    let state = TempStateDir::new();
    let ctx = projection_context(&state);
    let mut options = FetchOptions {
        respect_robots: false,
        extract: ExtractOptions {
            reveal: pleb::extract::RevealPolicy::Disclosures,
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
    use pleb::fetch::sha256_hex;
    use pleb::policy::{page_cache::page_cache_stats, ResourcePolicy};
    let (base, total, assets, conditional) = spawn_projection_server().await;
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
    assert_eq!(total.load(Ordering::SeqCst), 1);
    assert_eq!(assets.load(Ordering::SeqCst), 0);
    assert_eq!(page_cache_stats(state.path()).entries, 0);

    let document_url = format!("{base}/document");
    let ok = fetch_document(&ctx, &document_url, &selected(digest.to_ascii_uppercase()))
        .await
        .unwrap();
    assert_eq!(ok.acquired_sha256, digest);
    let total_after_http = total.load(Ordering::SeqCst);
    assert_eq!(
        fetch_document(&ctx, &document_url, &mismatch)
            .await
            .unwrap_err()
            .kind(),
        "digest_mismatch"
    );
    assert_eq!(total.load(Ordering::SeqCst), total_after_http);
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
    use pleb::fetch::sha256_hex;
    use pleb::policy::page_cache::page_cache_stats;

    const OLD: &str = "# Original document\n\nOriginal body.";
    const NEW: &str = "# Updated document\n\nReplacement body.";
    const PDF: &str = "%PDF-1.7\n";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let conditional_count = Arc::new(AtomicUsize::new(0));
    let server_conditional_count = conditional_count.clone();
    let server = tokio::spawn(async move {
        let mut revoked = false;
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut bytes = [0; 4096];
            let size = socket.read(&mut bytes).await.unwrap();
            let request = String::from_utf8_lossy(&bytes[..size]);
            let path = request.split_whitespace().nth(1).unwrap();
            let conditional = request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
            if conditional {
                server_conditional_count.fetch_add(1, Ordering::SeqCst);
            }
            let (status, cache_headers, body) = match (path, conditional) {
                ("/revoked", true) => {
                    revoked = true;
                    ("304 Not Modified", "Cache-Control: no-store\r\n", "")
                }
                ("/revoked", false) if revoked => ("200 OK", "Cache-Control: no-store\r\n", NEW),
                ("/replacement", true) => ("200 OK", "Cache-Control: no-store\r\n", NEW),
                ("/pdf-replacement", true) => ("200 OK", "Cache-Control: no-store\r\n", PDF),
                ("/cacheable", true) => ("200 OK", "Cache-Control: max-age=3600\r\n", NEW),
                (_, false) => (
                    "200 OK",
                    "Cache-Control: no-cache\r\nETag: \"old\"\r\n",
                    OLD,
                ),
                _ => panic!("unexpected request for {path}"),
            };
            let content_type = if path == "/pdf-replacement" && conditional {
                "application/pdf"
            } else {
                "text/markdown"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{cache_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        ..Default::default()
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

    let revoked = format!("{base}/revoked");
    fetch_document(&ctx, &revoked, &old).await.unwrap();
    assert_eq!(page_cache_stats(state.path()).entries, 1);
    let output = fetch_document(&ctx, &revoked, &new).await.unwrap();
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
        let url = format!("{base}/{path}");
        fetch_document(&ctx, &url, &old).await.unwrap();
        assert_eq!(page_cache_stats(state.path()).entries, 1);
        assert!(matches!(
            fetch_document(&ctx, &url, &old).await,
            Err(FetchError::DigestMismatch { actual, .. }) if actual == sha256_hex(replacement.as_bytes())
        ));
        assert_eq!(page_cache_stats(state.path()).entries, remaining_entries);
    }
    let cacheable = format!("{base}/cacheable");
    assert!(!fetch_document(&ctx, &cacheable, &new).await.unwrap().cached);
    assert_eq!(conditional_count.load(Ordering::SeqCst), 5);
    server.abort();
}

#[tokio::test]
async fn explicit_proxy_routes_through_proxy_and_fails_closed_when_unreachable() {
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let origin_hits_srv = Arc::clone(&origin_hits);
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = origin_listener.accept().await {
            let hits = Arc::clone(&origin_hits_srv);
            tokio::spawn(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\ndirect-origin";
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_srv = Arc::clone(&proxy_hits);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = proxy_listener.accept().await {
            let hits = Arc::clone(&proxy_hits_srv);
            tokio::spawn(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 18\r\nConnection: close\r\n\r\nvia-loopback-proxy";
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    // Reserve and drop a loopback port to get a closed proxy endpoint.
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let storage = TempStateDir::new();
    let target_url = format!("http://127.0.0.1:{}/proxied", origin_addr.port());
    let live_proxy = format!("http://127.0.0.1:{}", proxy_addr.port());
    let closed_proxy = format!("http://127.0.0.1:{closed_port}");

    // 1. Live proxy: TransportClient::new_direct must traverse the proxy, not bypass it.
    let client = pleb::transport::TransportClient::new_direct(
        storage.path(),
        Some(&live_proxy),
        Duration::from_secs(5),
    )
    .unwrap();
    let resp = client.get(&target_url).await.unwrap();
    assert_eq!(resp.text(), "via-loopback-proxy");
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    assert_eq!(origin_hits.load(Ordering::SeqCst), 0);

    // 2. Closed proxy: both direct and ephemeral direct clients must fail closed.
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
    assert_eq!(origin_hits.load(Ordering::SeqCst), 0);

    origin_srv.abort();
    proxy_srv.abort();
}

#[tokio::test]
async fn map_blocks_cross_port_and_userinfo_sitemap_ssrf_and_redirects() {
    let victim_hits = Arc::new(AtomicUsize::new(0));
    let victim_hits_srv = Arc::clone(&victim_hits);
    let victim_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let victim_addr = victim_listener.local_addr().unwrap();
    let victim_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = victim_listener.accept().await {
            victim_hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: 23\r\nConnection: close\r\n\r\n<urlset></urlset>      ";
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let victim_origin = format!("http://127.0.0.1:{}", victim_addr.port());
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_base = format!("http://127.0.0.1:{}", origin_addr.port());
    let origin_base_srv = origin_base.clone();
    let victim_origin_srv = victim_origin.clone();
    let origin_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = origin_listener.accept().await {
            let origin = origin_base_srv.clone();
            let victim = victim_origin_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/robots.txt" => {
                        let body = format!(
                            "User-agent: *\nAllow: /\nSitemap: {victim}/from-robots.xml\nSitemap: http://user:pass@127.0.0.1:{}/userinfo.xml\n",
                            origin.rsplit(':').next().unwrap()
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/sitemap.xml" => {
                        let body = format!(
                            "<sitemapindex><sitemap><loc>{victim}/from-index.xml</loc></sitemap><sitemap><loc>{origin}/redir-sm.xml</loc></sitemap><sitemap><loc>{origin}/valid-sm.xml</loc></sitemap></sitemapindex>"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/redir-sm.xml" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: {victim}/from-redirect.xml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    "/valid-sm.xml" => {
                        let body = format!("<urlset><url><loc>{origin}/ok-page</loc></url></urlset>");
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 39\r\nConnection: close\r\n\r\n<html><body><h1>Seed</h1></body></html>".to_string(),
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        cef_renderer_executable: Some(state.path().join("no-cef")),
        ..Default::default()
    })
    .unwrap();
    let out = map(
        &ctx,
        &format!("{origin_base}/"),
        MapOptions {
            use_sitemap: true,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(victim_hits.load(Ordering::SeqCst), 0);
    assert!(
        out.urls.iter().any(|u| u.ends_with("/ok-page")),
        "valid same-origin sitemap entry should still be discovered: {:?}",
        out.urls
    );

    origin_srv.abort();
    victim_srv.abort();
}

#[tokio::test]
async fn fetch_raw_and_staged_asset_enforce_post_redirect_robots_and_challenge_classification() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let base_srv = base.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let origin = base_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/robots.txt" => {
                        let body = "User-agent: *\nDisallow: /disallowed\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/redir-to-disallowed" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: {origin}/disallowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    "/disallowed" => {
                        let body = "secret raw asset";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/cf-challenge" => {
                        let body = "<html><title>Just a moment...</title><body>Checking your browser</body></html>";
                        format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\ncf-mitigated: challenge\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        cef_renderer_executable: Some(state.path().join("no-cef")),
        ..Default::default()
    })
    .unwrap();

    // 1. Post-redirect robots check blocks redirected destination for both fetch_raw and fetch_staged_asset.
    let raw_robots = fetch_raw(&ctx, &format!("{base}/redir-to-disallowed"), true)
        .await
        .unwrap_err();
    assert!(
        matches!(raw_robots, FetchError::RobotsDisallowed { .. }),
        "expected RobotsDisallowed, got {raw_robots:?}"
    );
    let staged_robots =
        pleb::fetch::fetch_staged_asset(&ctx, &format!("{base}/redir-to-disallowed"), None, true)
            .await
            .unwrap_err();
    assert!(
        matches!(staged_robots, FetchError::RobotsDisallowed { .. }),
        "expected RobotsDisallowed, got {staged_robots:?}"
    );

    // 2. Definitive challenge headers classify as FetchError::Challenge (exit code 2), not HttpError.
    let raw_challenge = fetch_raw(&ctx, &format!("{base}/cf-challenge"), false)
        .await
        .unwrap_err();
    assert!(
        matches!(raw_challenge, FetchError::Challenge { status: 403, .. }),
        "expected Challenge, got {raw_challenge:?}"
    );
    assert_eq!(raw_challenge.exit_code(), 2);

    let staged_challenge =
        pleb::fetch::fetch_staged_asset(&ctx, &format!("{base}/cf-challenge"), None, false)
            .await
            .unwrap_err();
    assert!(
        matches!(staged_challenge, FetchError::Challenge { status: 403, .. }),
        "expected Challenge, got {staged_challenge:?}"
    );
    assert_eq!(staged_challenge.exit_code(), 2);

    server.abort();
}

#[tokio::test]
async fn wave2_discourse_raw_mirror_and_env_proxy_routing_cache_and_public_only_custody() {
    use pleb::transport::ProxyPolicy;

    // 1. Discourse `<meta name="generator">` loopback fetch negotiates `/raw/<id>` mirror end-to-end.
    let disc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let disc_addr = disc_listener.local_addr().unwrap();
    let disc_srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = disc_listener.accept().await {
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
                let resp = if path == "/raw/12345" {
                    let body = "alice | 2026-12-14 00:00:00 UTC | #1\n\nDiscourse raw mirror body DISCOURSE_RAW_TEST_882.";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let body = concat!(
                        "<!doctype html><html><head><meta charset=\"utf-8\">",
                        "<meta name=\"generator\" content=\"Discourse 3.4.0 - https://github.com/discourse/discourse\">",
                        "<title>Topic Slug</title></head><body><main><h1>Topic Slug</h1>",
                        "<p>HTML fallback topic body with enough prose to pass classification without shell warnings.</p>",
                        "</main></body></html>"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let disc_state = TempStateDir::new();
    let disc_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: disc_state.path().to_path_buf(),
        use_daemon: false,
        no_web_bot_auth: true,
        cef_renderer_executable: Some(disc_state.path().join("no-cef")),
        ..Default::default()
    })
    .unwrap();
    let topic_url = format!("http://{disc_addr}/t/topic-slug/12345");
    let disc_out = fetch_document(
        &disc_ctx,
        &topic_url,
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(disc_out.strategy, "markdown_mirror");
    assert_eq!(
        disc_out.representation_url.as_deref(),
        Some(format!("http://{disc_addr}/raw/12345").as_str())
    );
    assert!(disc_out.content.contains("DISCOURSE_RAW_TEST_882"));

    // `--source literal` bypasses Discourse raw mirror synthesis.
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
    disc_srv.abort();

    // 2. `--proxy env` loopback routing:
    //    - routes non-bypassed HTTP targets through HTTP_PROXY (with Proxy-Authorization)
    //    - bypasses NO_PROXY (`host:port`) directly without leaking Proxy-Authorization on redirect
    //    - bypasses page-cache (never caches or replays under ProxyPolicy::Env)
    //    - fails closed on `--public-only`
    let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct_addr = direct_listener.local_addr().unwrap();
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let direct_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let direct_hits_srv = Arc::clone(&direct_hits);
    let proxy_hits_srv = Arc::clone(&proxy_hits);

    let direct_srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = direct_listener.accept().await {
            let hits = Arc::clone(&direct_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    !req.lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("proxy-authorization:")),
                    "direct server must never receive Proxy-Authorization: {req}"
                );
                let body = "<html><head><title>Direct Target</title></head><body><main><h1>Direct Target</h1><p>Served directly via bypass rule.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let proxy_srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = proxy_listener.accept().await {
            let hits = Arc::clone(&proxy_hits_srv);
            let direct_port = direct_addr.port();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                assert!(
                    req.lines().any(|l| l
                        .to_ascii_lowercase()
                        .starts_with("proxy-authorization: basic ")),
                    "proxy hop expected Proxy-Authorization: {req}"
                );
                let resp = if first.contains("/redir-to-direct") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{direct_port}/landed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    let body = "<html><head><title>Proxied Target</title></head><body><main><h1>Proxied Target</h1><p>Served through env proxy.</p></main></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let env_state = TempStateDir::new();
    let policy = ProxyPolicy::from_env_vars(
        Some(&format!("http://proxyuser:proxypass@{proxy_addr}")),
        None,
        Some(&format!(
            "127.0.0.1:{}, *.bypass.internal, 10.0.0.0/8, [::1]:9999",
            direct_addr.port()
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
        state_dir: env_state.path().to_path_buf(),
        proxy: policy,
        use_daemon: false,
        no_web_bot_auth: true,
        cef_renderer_executable: Some(env_state.path().join("no-cef")),
        ..Default::default()
    })
    .unwrap();

    // Non-bypassed URL routes through HTTP_PROXY and never admits to page-cache.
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
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 2);

    // NO_PROXY bypassed URL hits direct server directly.
    let bypassed = fetch_document(
        &env_ctx,
        &format!("http://{direct_addr}/direct"),
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert!(bypassed
        .content
        .contains("Served directly via bypass rule."));
    assert_eq!(direct_hits.load(Ordering::SeqCst), 1);

    // Redirect proxy -> NO_PROXY direct strips Proxy-Authorization and succeeds cleanly.
    let hopped = fetch_document(
        &env_ctx,
        "http://127.0.0.1:65430/redir-to-direct",
        &FetchOptions::default(),
    )
    .await
    .unwrap();
    assert!(hopped.content.contains("Served directly via bypass rule."));
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 3);
    assert_eq!(direct_hits.load(Ordering::SeqCst), 2);

    // `--public-only` fails closed under ProxyPolicy::Env.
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

    proxy_srv.abort();
    direct_srv.abort();
}

#[tokio::test]
async fn limited_map_uses_article_labels_before_cutting_the_inventory() {
    let base = spawn_mock_server().await;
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
                &format!("{base}/inventory/index"),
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
                [format!("{base}/ref/{want}")],
                "{use_sitemap} {focus:?}"
            );
            assert_eq!(result.from_sitemap, usize::from(use_sitemap));
            assert_eq!(result.pages_attempted, 1);
        }
    }
}

async fn spawn_w1b_mock_cdp_server(
    target_prefix: String,
    cdp_hits: Arc<AtomicUsize>,
    html: String,
) -> String {
    use pleb::transport::cdp::ws::{accept_server_with_headers, WsMessage};
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let target_prefix = target_prefix.clone();
            let cdp_hits = Arc::clone(&cdp_hits);
            let html = html.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                    return;
                };
                while let Ok(Some(msg)) = ws.recv().await {
                    let WsMessage::Text(text) = msg else {
                        if matches!(msg, WsMessage::Close) {
                            let _ = ws.send(WsMessage::Close).await;
                            break;
                        }
                        continue;
                    };
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let id = val["id"].as_i64().unwrap_or(0);
                    let method = val["method"].as_str().unwrap_or("");
                    let sid = val["sessionId"].as_str();
                    let reply = |result: serde_json::Value| {
                        let mut obj = json!({ "id": id, "result": result });
                        if let Some(s) = sid {
                            obj["sessionId"] = json!(s);
                        }
                        WsMessage::Text(obj.to_string())
                    };
                    let event = |name: &str, params: serde_json::Value| {
                        let mut obj = json!({ "method": name, "params": params });
                        if let Some(s) = sid {
                            obj["sessionId"] = json!(s);
                        }
                        WsMessage::Text(obj.to_string())
                    };
                    let messages = match method {
                        "Target.createTarget" => vec![reply(json!({ "targetId": "t-w1b" }))],
                        "Target.attachToTarget" => vec![reply(json!({ "sessionId": "s-w1b" }))],
                        "Target.closeTarget" | "Page.enable" | "Network.enable"
                        | "Fetch.enable" => vec![reply(json!({}))],
                        "Page.getFrameTree" => {
                            vec![reply(
                                json!({ "frameTree": { "frame": { "id": "mf-w1b" } } }),
                            )]
                        }
                        "Page.navigate" => {
                            let nav_url = val["params"]["url"]
                                .as_str()
                                .unwrap_or(&target_prefix)
                                .to_string();
                            cdp_hits.fetch_add(1, Ordering::SeqCst);
                            vec![
                                event(
                                    "Network.responseReceived",
                                    json!({
                                        "requestId": "req-w1b",
                                        "frameId": "mf-w1b",
                                        "type": "Document",
                                        "response": {
                                            "url": nav_url,
                                            "status": 200,
                                            "mimeType": "text/html",
                                            "headers": {
                                                "Content-Type": "text/html; charset=utf-8"
                                            }
                                        }
                                    }),
                                ),
                                reply(json!({ "frameId": "mf-w1b", "loaderId": "req-w1b" })),
                                event("Page.loadEventFired", json!({})),
                            ]
                        }
                        "Kitesurf.getPageState" => vec![reply(json!({ "seq": 1 }))],
                        "DOM.getDocument" => vec![reply(json!({ "root": { "nodeId": 1 } }))],
                        "DOM.getOuterHTML" => vec![reply(json!({ "outerHTML": html }))],
                        _ => vec![reply(json!({}))],
                    };
                    for out in messages {
                        if ws.send(out).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    format!("ws://{addr}/devtools/browser")
}

#[tokio::test]
async fn w1b_precedence_matrix_cache_learned_hint_explicit_rule_literal_and_no_cache() {
    use pleb::policy::SiteCache;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let html_hits = Arc::new(AtomicUsize::new(0));
    let mirror_hits = Arc::new(AtomicUsize::new(0));
    let html_hits_c = Arc::clone(&html_hits);
    let mirror_hits_c = Arc::clone(&mirror_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let html_hits = Arc::clone(&html_hits_c);
            let mirror_hits = Arc::clone(&mirror_hits_c);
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
                let resp = match path {
                    "/doc" => {
                        html_hits.fetch_add(1, Ordering::SeqCst);
                        let body = "<html><head><title>Doc HTML</title></head><body><main><h1>Doc HTML</h1><p>Literal HTML representation body.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=300\r\nLink: </doc.md>; rel=\"alternate\"; type=\"text/markdown\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/doc.md" => {
                        mirror_hits.fetch_add(1, Ordering::SeqCst);
                        let body = "# Doc Mirror\n\nMarkdown mirror representation body.\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let doc_url = format!("{base}/doc");
    let cdp_hits = Arc::new(AtomicUsize::new(0));
    let cdp_url = spawn_w1b_mock_cdp_server(
        base.clone(),
        Arc::clone(&cdp_hits),
        "<html><head><title>CDP Rendered</title></head><body><main><h1>CDP Rendered</h1><p>Rendered via CDP browser.</p></main></body></html>".into(),
    )
    .await;

    // Pair A: fresh compatible mirror beats learned site_cache browser hint,
    // while `--source literal` bypasses the cached mirror and `--no-cache`
    // bypasses page cache without erasing the learned CDP hint.
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        cdp_url: Some(cdp_url.clone()),
        prefer_cdp: true,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();

    let seeded = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Auto,
            source: SourceMode::Auto,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!seeded.cached);
    assert_eq!(seeded.strategy, "markdown_mirror");
    assert!(seeded.content.contains("Markdown mirror representation"));
    assert_eq!(html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1);

    let site_key = SiteCache::key(&url::Url::parse(&doc_url).unwrap());
    ctx.site_cache.record(&site_key, "cdp");

    // Fresh compatible entry beats learned CDP hint (0 CDP hits, 0 extra origin hits).
    let fresh_hit = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Auto,
            source: SourceMode::Auto,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(fresh_hit.cached);
    assert_eq!(fresh_hit.strategy, "markdown_mirror");
    assert_eq!(cdp_hits.load(Ordering::SeqCst), 0);
    assert_eq!(html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1);

    // `--source literal` cannot replay a cached markdown_mirror entry; it uses the learned CDP hint.
    let literal_res = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Auto,
            source: SourceMode::Literal,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!literal_res.cached);
    assert_eq!(literal_res.strategy, "cdp");
    assert!(literal_res.content.contains("Rendered via CDP browser."));
    assert_eq!(cdp_hits.load(Ordering::SeqCst), 1);

    // `--no-cache` bypasses fresh page cache reuse without erasing the learned CDP hint.
    let no_cache_res = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Auto,
            source: SourceMode::Auto,
            no_cache: true,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!no_cache_res.cached);
    assert_eq!(no_cache_res.strategy, "cdp");
    assert_eq!(cdp_hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        ctx.site_cache.get(&site_key).map(|e| e.strategy),
        Some("cdp".into()),
        "--no-cache must preserve independent learned browser preference"
    );

    // Pair B: explicit site rule (`render = "cdp"`) wins even when a fresh compatible cache entry exists.
    let ruled_state = TempStateDir::new();
    std::fs::write(
        ruled_state.path().join("site-rules.json"),
        serde_json::json!({
            "rules": {
                "127.0.0.1": { "render": "cdp" }
            }
        })
        .to_string(),
    )
    .unwrap();
    let ruled_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: ruled_state.path().to_path_buf(),
        use_daemon: false,
        cdp_url: Some(cdp_url),
        prefer_cdp: true,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();
    let seeded_rule = fetch_document(
        &ruled_ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Cronet,
            source: SourceMode::Auto,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!seeded_rule.cached);
    assert_eq!(seeded_rule.strategy, "markdown_mirror");

    let ruled_auto = fetch_document(
        &ruled_ctx,
        &doc_url,
        &FetchOptions {
            render: RenderMode::Auto,
            source: SourceMode::Auto,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!ruled_auto.cached);
    assert_eq!(ruled_auto.strategy, "cdp");
    assert_eq!(cdp_hits.load(Ordering::SeqCst), 3);

    server.abort();
}

#[tokio::test]
async fn w1b_304_revision_loss_falls_back_unconditionally_without_overwriting_winner() {
    use pleb::http_evidence::HttpCacheEvidence;
    use pleb::policy::page_cache::{now_unix_secs, AcceptClass, PageCacheKey, PageCacheStoreInput};
    use pleb::policy::PageCacheLookup;
    use tokio::sync::Notify;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let got_conditional = Arc::new(Notify::new());
    let release_304 = Arc::new(Notify::new());
    let cond_hits = Arc::new(AtomicUsize::new(0));
    let uncond_hits = Arc::new(AtomicUsize::new(0));

    let got_conditional_c = Arc::clone(&got_conditional);
    let release_304_c = Arc::clone(&release_304);
    let cond_hits_c = Arc::clone(&cond_hits);
    let uncond_hits_c = Arc::clone(&uncond_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let got_conditional = Arc::clone(&got_conditional_c);
            let release_304 = Arc::clone(&release_304_c);
            let cond_hits = Arc::clone(&cond_hits_c);
            let uncond_hits = Arc::clone(&uncond_hits_c);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if req.contains("if-none-match: \"v1\"") {
                    cond_hits.fetch_add(1, Ordering::SeqCst);
                    got_conditional.notify_one();
                    release_304.notified().await;
                    let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nCache-Control: public, max-age=120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    uncond_hits.fetch_add(1, Ordering::SeqCst);
                    let body = "<html><head><title>Retry Body</title></head><body><main><h1>Retry Body</h1><p>Unconditional retry fallback content.</p></main></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=300\r\nETag: \"v-retry\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_page_cache_for_tests: true,
            ..Default::default()
        })
        .unwrap(),
    );
    let url_str = format!("http://{addr}/raced");
    let parsed = url::Url::parse(&url_str).unwrap();
    let key = PageCacheKey::build(&parsed, AcceptClass::Html).key_hex();
    let now = now_unix_secs();

    // Seed an already-stale v1 entry with ETag "v1".
    let mut ev_v1 = HttpCacheEvidence::hop_accumulator(true);
    ev_v1.markdown_discovery_checked = true;
    ev_v1.capture_header_at("Cache-Control", "max-age=0", now);
    ev_v1.capture_header_at("ETag", "\"v1\"", now);
    assert!(ctx
        .page_cache
        .store(
            ctx.page_cache.current_generation(),
            None,
            &key,
            &PageCacheStoreInput {
                request_url: url_str.clone(),
                final_url: url_str.clone(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "http1".into(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"<html><body><p>Stale v1</p></body></html>",
            },
            &ev_v1,
            now,
        )
        .unwrap());
    let (PageCacheLookup::Stale(stale_v1), gen) = ctx.page_cache.lookup_with_generation(&key, now)
    else {
        panic!("expected stale v1 entry");
    };

    let ctx_task = Arc::clone(&ctx);
    let url_task = url_str.clone();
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

    // Wait until the conditional GET (If-None-Match: "v1") is in flight, then commit winner v2.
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
            &PageCacheStoreInput {
                request_url: url_str.clone(),
                final_url: url_str.clone(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "http1".into(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"<html><body><main><p>Winning v2</p></main></body></html>",
            },
            &ev_v2,
            now,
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

    // Winning v2 record must remain intact (skip_cache_admit prevented retry overwrite).
    let PageCacheLookup::Fresh(stored) = ctx.page_cache.lookup(&key, now) else {
        panic!("expected winning v2 entry to remain fresh");
    };
    assert_eq!(stored.etag.as_deref(), Some("\"v2-winner\""));
    assert!(stored.body.windows(10).any(|w| w == b"Winning v2"));

    server.abort();
}

#[tokio::test]
async fn w1b_post_extraction_pdf_admission_commits_valid_and_evicts_stale_on_corrupt() {
    use pleb::policy::page_cache::{now_unix_secs, page_cache_stats, AcceptClass, PageCacheKey};
    use pleb::policy::PageCacheLookup;
    use std::sync::atomic::AtomicBool;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let serve_corrupt = Arc::new(AtomicBool::new(false));
    let serve_corrupt_c = Arc::clone(&serve_corrupt);
    let valid_pdf = common::build_minimal_text_pdf(&["Async PDF cache admission body."]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let serve_corrupt = Arc::clone(&serve_corrupt_c);
            let valid_pdf = valid_pdf.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let is_corrupt = serve_corrupt.load(Ordering::SeqCst);
                let (cc, body): (&str, &[u8]) = if is_corrupt {
                    ("public, max-age=300", b"%PDF-1.4\ncorrupt-payload")
                } else {
                    ("max-age=0", &valid_pdf)
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nCache-Control: {cc}\r\nETag: \"pdf-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(body).await;
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        ..Default::default()
    })
    .unwrap();
    let pdf_url = format!("http://{addr}/report.pdf");
    let key = PageCacheKey::build(&url::Url::parse(&pdf_url).unwrap(), AcceptClass::Html).key_hex();
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        respect_robots: false,
        ..Default::default()
    };

    // Valid PDF commits post-extraction via async commit_or_evict_async.
    let first = fetch_document(&ctx, &pdf_url, &opts).await.unwrap();
    assert!(!first.cached);
    assert!(first.content.contains("Async PDF cache admission body."));
    assert_eq!(page_cache_stats(state.path()).entries, 1);
    assert!(matches!(
        ctx.page_cache.lookup(&key, now_unix_secs()),
        PageCacheLookup::Stale(_)
    ));

    // Corrupt PDF fails extraction and evicts the stale entry via async evict_if_matches_async.
    serve_corrupt.store(true, Ordering::SeqCst);
    let err = fetch_document(&ctx, &pdf_url, &opts)
        .await
        .expect_err("corrupt PDF must fail extraction");
    assert!(matches!(err, FetchError::UnsupportedContentType { .. }));
    assert!(matches!(
        ctx.page_cache.lookup(&key, now_unix_secs()),
        PageCacheLookup::Miss
    ));

    server.abort();
}
