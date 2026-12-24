use crate::common::{build_minimal_text_pdf, TempStateDir};

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::{clear_state_dir, RuntimeConfig, RuntimeContext};
use pleb::crawl::{crawl, map, CrawlOptions, DocumentLeafKind, MapOptions};
use pleb::extract::ExtractOptions;
use pleb::fetch::{fetch_document, ContentOutcome, FetchError, FetchOptions};
use pleb::policy::page_cache::{page_cache_stats, AcceptClass};
use pleb::policy::RenderMode;

fn cache_ctx(dir: &TempStateDir) -> RuntimeContext {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        use_daemon: false,
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn fresh_hit_serves_section_offset_focus_no_cache_bypasses_and_status_reports_stats() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let html = concat!(
        "<!doctype html><html><head><title>System Guide</title></head><body><main>",
        "<h1>System Guide</h1>",
        "<h2>Overview</h2><p>High-level system overview text for testing pagination cache hits.</p>",
        "<h2>Architecture</h2><p>Latency budget targets sub-50ms p99 across storage shards.</p>",
        "<h2>Operations</h2><p>Runbooks for graceful restarts and zero-downtime rollouts.</p>",
        "</main></body></html>"
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_c);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let url = format!("{base}/guide");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);

    let first = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!first.cached);
    assert_eq!(first.content_outcome, ContentOutcome::Complete);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Follow-up --section, --focus, and --offset reads hit cache with ZERO network requests.
    let sec = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            extract: ExtractOptions {
                sections: vec!["Architecture".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(sec.cached);
    assert_eq!(sec.acquired_sha256, first.acquired_sha256);
    assert!(sec.content.contains("Latency budget targets"));
    assert!(!sec.content.contains("Runbooks for graceful"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let focused = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            extract: ExtractOptions {
                focus: Some("latency".to_string()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(focused.cached);
    assert!(focused.content.contains("Latency budget"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let sliced = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            extract: ExtractOptions {
                offset: 20,
                max_bytes: Some(120),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(sliced.cached);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // --no-cache bypasses local cache and hits origin.
    let bypassed = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            no_cache: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!bypassed.cached);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // `pleb status --json` reports page_cache { entries, bytes }.
    let status_out = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args([
            "--state-dir",
            dir.path().to_str().unwrap(),
            "--json",
            "status",
        ])
        .output()
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["page_cache"]["entries"], 1);
    assert!(status_json["page_cache"]["bytes"].as_u64().unwrap() > 0);

    server.abort();
}

#[tokio::test]
async fn outline_and_section_share_a_cached_markdown_response() {
    let hits = Arc::new(AtomicUsize::new(0));
    let origin_hits = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/guide.md", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let body =
            "Guide\n=====\n\nSetup\n-----\n\nInstall the client.\n\n## Usage\n\nRun the client.";
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buffer = [0; 4096];
            if socket.read(&mut buffer).await.unwrap_or(0) == 0 {
                continue;
            }
            origin_hits.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nCache-Control: public, max-age=120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let options = FetchOptions {
        render: RenderMode::Cronet,
        extract: ExtractOptions {
            outline: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let outline = fetch_document(&ctx, &url, &options).await.unwrap();
    assert!(!outline.cached);
    assert!(outline.content.contains("- ## Setup ("));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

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
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn stale_entry_revalidates_304_and_evicts_when_304_declares_no_store() {
    let reval_hits = Arc::new(AtomicUsize::new(0));
    let revoke_hits = Arc::new(AtomicUsize::new(0));
    let reval_c = Arc::clone(&reval_hits);
    let revoke_c = Arc::clone(&revoke_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let reval_hits = Arc::clone(&reval_c);
            let revoke_hits = Arc::clone(&revoke_c);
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
                let has_v1 = req.lines().any(|l| {
                    l.to_ascii_lowercase().contains("if-none-match:") && l.contains("\"v1\"")
                });

                let resp = match path {
                    "/reval" => {
                        reval_hits.fetch_add(1, Ordering::SeqCst);
                        if has_v1 {
                            "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nCache-Control: public, max-age=120\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            let body = "<html><body><main><h1>Revalidated Page</h1><p>Stable body content.</p></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-cache\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        }
                    }
                    "/revoke" => {
                        let count = revoke_hits.fetch_add(1, Ordering::SeqCst) + 1;
                        if has_v1 && count == 2 {
                            "HTTP/1.1 304 Not Modified\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n".to_string()
                        } else if count == 1 {
                            let body = "<html><body><main><h1>Initial Revokable</h1><p>Old version.</p></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-cache\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            let body = "<html><body><main><h1>Fresh Replacement</h1><p>Updated uncacheable content.</p></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        }
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    // 1. First fetch stores `no-cache` + ETag at expires_at = now.
    let r1 = fetch_document(&ctx, &format!("{base}/reval"), &opts)
        .await
        .unwrap();
    assert!(!r1.cached);
    assert!(r1.content.contains("Stable body content"));
    assert_eq!(reval_hits.load(Ordering::SeqCst), 1);

    // 2. Second fetch sends If-None-Match -> 304 refreshes TTL -> cached = true.
    let r2 = fetch_document(&ctx, &format!("{base}/reval"), &opts)
        .await
        .unwrap();
    assert!(r2.cached);
    assert!(r2.content.contains("Stable body content"));
    assert_eq!(reval_hits.load(Ordering::SeqCst), 2);

    // 3. Third fetch is now fresh (max-age=120 from 304) -> zero origin request!
    let r3 = fetch_document(&ctx, &format!("{base}/reval"), &opts)
        .await
        .unwrap();
    assert!(r3.cached);
    assert_eq!(reval_hits.load(Ordering::SeqCst), 2);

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

    server.abort();
}

#[tokio::test]
async fn non_cacheable_policies_and_redirect_set_cookie_are_never_cached() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_c);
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
                let body = "<html><body><main><h1>Policy Page</h1><p>Substantive body text.</p></main></body></html>";
                let resp = match path {
                    "/redir-signed" => "HTTP/1.1 302 Found\r\nLocation: /via?token=secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/via?token=secret" => "HTTP/1.1 302 Found\r\nLocation: /clean-target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/signed-mirror" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nLink: </clean.md?sig=x&se=y>; rel=\"alternate\"; type=\"text/markdown\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body),
                    "/redir-cookie" => "HTTP/1.1 302 Found\r\nLocation: /clean-target\r\nSet-Cookie: sid=abc; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/clean-target" | "/clean-target?api_key=x" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/no-store" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/private" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: private, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/vary-cookie" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: Cookie\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/vary-star" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: *\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/cookie-html" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: sid=abc\r\nLink: </clean.md>; rel=\"alternate\"; type=\"text/markdown\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/clean.md" | "/clean.md?sig=x&se=y" => {
                        assert!(!req.to_ascii_lowercase().contains("\r\ncookie:"));
                        let md = "# Public mirror\n\nIndependent of the cookie-setting HTML page.";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", md.len(), md)
                    }
                    "/vary-auth" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: Authorization, Accept-Encoding\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/vary-accept" if req.to_ascii_lowercase().contains("accept: text/markdown") => {
                        let md = "# Negotiated variant";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nVary: accept\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", md.len(), md)
                    }
                    "/vary-accept" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: Accept, Accept-Encoding\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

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
        let hits_before = hits.load(Ordering::SeqCst);
        let v2 = fetch_document(&ctx, &format!("{base}/{path}"), &opts)
            .await
            .unwrap();
        assert!(v2.cached);
        assert_eq!(hits.load(Ordering::SeqCst), hits_before);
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
    let browser_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_owned(),
        use_daemon: false,
        allow_local_page_cache_for_tests: true,
        cdp_url: Some(format!("ws://{browser_addr}/devtools/browser/unexpected")),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(browser_ctx.site_cache.get(&site).unwrap().strategy, "cdp");
    let before = hits.load(Ordering::SeqCst);
    // Fail on the first connection, even if CDP could fall back to the cache.
    let auto = FetchOptions::default();
    let replay = tokio::select! {
        biased;
        _=browser.accept()=>panic!("fresh cache hit contacted the learned browser"),
        result=fetch_document(&browser_ctx,&url,&auto)=>result.unwrap(),
    };
    assert!(replay.cached && replay.content.contains("Policy Page"));
    assert_eq!(hits.load(Ordering::SeqCst), before);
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
        matches!(ctx.page_cache.lookup(&key,pleb::policy::page_cache::now_unix_secs()),pleb::policy::PageCacheLookup::Fresh(entry) if !entry.verified_public_egress)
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
            std::time::Duration::from_secs(5),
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
    let after = hits.load(Ordering::SeqCst);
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
    assert_eq!(hits.load(Ordering::SeqCst), after);
    let follow = fetch_document(&ctx, &cookie_url, &opts).await.unwrap();
    assert!(follow.cached);
    assert_eq!(follow.strategy, "markdown_mirror");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        after + 1,
        "HTML must refetch, mirror must not"
    );

    server.abort();
}

#[tokio::test]
async fn robots_recheck_blocks_cached_hit_corrupt_entry_recovers_and_auth_bypasses_cache() {
    let disallow_robots = Arc::new(AtomicBool::new(false));
    let page_hits = Arc::new(AtomicUsize::new(0));
    let disallow_c = Arc::clone(&disallow_robots);
    let page_hits_c = Arc::clone(&page_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let disallow = Arc::clone(&disallow_c);
            let page_hits = Arc::clone(&page_hits_c);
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
                    "/robots.txt" => {
                        let body = if disallow.load(Ordering::SeqCst) {
                            "User-agent: *\nDisallow: /gated\n"
                        } else {
                            "User-agent: *\nAllow: /\n"
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/gated" => {
                        page_hits.fetch_add(1, Ordering::SeqCst);
                        let body = "<html><body><main><h1>Gated Doc</h1><p>Cached body text.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let url = format!("{base}/gated");
    let dir = TempStateDir::new();
    let ctx1 = cache_ctx(&dir);

    // 1. Initial fetch allowed by robots.txt -> caches entry.
    let ok = fetch_document(
        &ctx1,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!ok.cached);
    assert_eq!(page_hits.load(Ordering::SeqCst), 1);

    // 2. Flip robots.txt to Disallow -> fresh context with same state_dir MUST reject cached hit!
    drop(ctx1);
    disallow_robots.store(true, Ordering::SeqCst);
    let ctx2 = cache_ctx(&dir);
    let blocked = fetch_document(
        &ctx2,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .expect_err("robots.txt disallow must block cached entry");
    assert!(matches!(blocked, FetchError::RobotsDisallowed { .. }));

    // 3. Authenticated RuntimeContext pointing at same state_dir MUST bypass existing cache!
    let pin = CookieDomainPin::parse("localhost").unwrap();
    let jar = PinnedCookieJar::from_json_bytes(br#"{"cookies":[]}"#, pin).unwrap();
    let auth_ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            allow_local_page_cache_for_tests: true,
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();
    let auth_url = format!("http://localhost:{}/gated", addr.port());
    let auth_res = fetch_document(
        &auth_ctx,
        &auth_url,
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!auth_res.cached);
    assert_eq!(page_hits.load(Ordering::SeqCst), 2);

    // 4. Corrupt the `.plebcache` file on disk -> unauthenticated fetch detects checksum mismatch and refetches.
    let cache_dir = dir.path().join("page-cache");
    let entry_file = std::fs::read_dir(&cache_dir)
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
            render: RenderMode::Cronet,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!recovered.cached);
    assert_eq!(page_hits.load(Ordering::SeqCst), 3);

    // 5. `clear_state_dir` wipes page-cache cleanly and resets stats to zero.
    assert_eq!(page_cache_stats(dir.path()).entries, 1);
    clear_state_dir(dir.path()).unwrap();
    assert_eq!(page_cache_stats(dir.path()).entries, 0);
    assert_eq!(page_cache_stats(dir.path()).bytes, 0);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardening_cache_304_no_cache_preservation_revision_cas_and_hop_privacy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let no_cache_hits = Arc::new(AtomicUsize::new(0));
    let priv_redir_hits = Arc::new(AtomicUsize::new(0));
    let conflict_hits = Arc::new(AtomicUsize::new(0));

    let nc_c = Arc::clone(&no_cache_hits);
    let pr_c = Arc::clone(&priv_redir_hits);
    let cf_c = Arc::clone(&conflict_hits);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let nc_c = Arc::clone(&nc_c);
            let pr_c = Arc::clone(&pr_c);
            let cf_c = Arc::clone(&cf_c);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let inm = req.lines().skip(1).find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("if-none-match")
                        .then(|| v.trim().to_string())
                });

                match path {
                    "/must-revalidate" => {
                        let hit = nc_c.fetch_add(1, Ordering::SeqCst) + 1;
                        if hit >= 2 && inm.as_deref() == Some("\"etag-nc\"") {
                            // 304 deliberately omits Cache-Control: stored `no-cache` MUST remain active!
                            let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"etag-nc\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                        } else {
                            let body = b"<html><body><main><h1>NC</h1><p>Always revalidate content.</p></main></body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-cache\r\nETag: \"etag-nc\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            let _ = stream.write_all(body).await;
                        }
                    }
                    "/private-redirect" => {
                        let resp = "HTTP/1.1 302 Found\r\nCache-Control: private\r\nLocation: /clean-final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    "/clean-final" => {
                        pr_c.fetch_add(1, Ordering::SeqCst);
                        let body = b"<html><body><main><h1>Final</h1><p>Clean final after private redirect.</p></main></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    }
                    "/conflicting-max-age" => {
                        cf_c.fetch_add(1, Ordering::SeqCst);
                        let body = b"<html><body><main><h1>Conflict</h1><p>Conflicting max-age.</p></main></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: max-age=60, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    }
                    _ => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    // 1. 200 with Cache-Control: no-cache + ETag -> 2nd read sends 304 (omitting CC) -> 3rd read MUST STILL hit origin!
    let nc_url = format!("http://127.0.0.1:{}/must-revalidate", addr.port());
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
    let pr_url = format!("http://127.0.0.1:{}/private-redirect", addr.port());
    let p1 = fetch_document(&ctx, &pr_url, &opts).await.unwrap();
    assert!(!p1.cached);
    let p2 = fetch_document(&ctx, &pr_url, &opts).await.unwrap();
    assert!(!p2.cached);
    assert_eq!(priv_redir_hits.load(Ordering::SeqCst), 2);

    // 3. Conflicting duplicate `max-age` directives fail closed (never cached).
    let cf_url = format!("http://127.0.0.1:{}/conflicting-max-age", addr.port());
    let c1 = fetch_document(&ctx, &cf_url, &opts).await.unwrap();
    assert!(!c1.cached);
    let c2 = fetch_document(&ctx, &cf_url, &opts).await.unwrap();
    assert!(!c2.cached);
    assert_eq!(conflict_hits.load(Ordering::SeqCst), 2);

    // 4. Revision CAS: a delayed 304 refresh cannot overwrite a newer 200 stored under the same key & generation.
    let cache = pleb::policy::PageCache::new(dir.path().to_path_buf());
    let key = pleb::policy::PageCacheKey::build(
        &url::Url::parse("https://cas.example.com/doc").unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    let ev_old = pleb::transport::HttpCacheEvidence {
        etag: Some("\"v1\"".to_string()),
        cache_control: vec!["no-cache".to_string()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    let gen0 = cache.current_generation();
    assert!(cache
        .store(
            gen0,
            None,
            &key,
            &pleb::policy::PageCacheStoreInput {
                request_url: "https://cas.example.com/doc".to_string(),
                final_url: "https://cas.example.com/doc".to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".to_string()),
                strategy: "http1".to_string(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"OLD_V1",
            },
            &ev_old,
            1_000,
        )
        .unwrap());
    let (pleb::policy::PageCacheLookup::Stale(stale_v1), gen_snap) =
        cache.lookup_with_generation(&key, 1_001)
    else {
        panic!("expected stale v1 entry");
    };
    // Concurrent writer publishes newer v2 before delayed 304 arrives.
    let ev_new = pleb::transport::HttpCacheEvidence {
        etag: Some("\"v2\"".to_string()),
        cache_control: vec!["max-age=600".to_string()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    assert!(cache
        .store(
            gen_snap,
            Some(stale_v1.revision),
            &key,
            &pleb::policy::PageCacheStoreInput {
                request_url: "https://cas.example.com/doc".to_string(),
                final_url: "https://cas.example.com/doc".to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".to_string()),
                strategy: "http1".to_string(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"NEW_V2",
            },
            &ev_new,
            1_002,
        )
        .unwrap());
    // Delayed 304 for stale_v1 MUST be rejected by revision CAS!
    let ev_304 = pleb::transport::HttpCacheEvidence {
        etag: Some("\"v1\"".to_string()),
        cache_control: vec!["max-age=600".to_string()],
        cache_evidence_complete: true,
        ..Default::default()
    };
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
        cache.lookup_with_generation(&key, 1_004)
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
                &pleb::policy::PageCacheStoreInput {
                    request_url: "https://cas.example.com/doc".to_string(),
                    final_url: "https://cas.example.com/doc".to_string(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/html".to_string()),
                    strategy: "http1".to_string(),
                    content_outcome: pleb::fetch::ContentOutcome::Complete,
                    body: b"ZOMBIE_200",
                },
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
    let key_hl = pleb::policy::PageCacheKey::build(
        &url::Url::parse("https://cas.example.com/header-light").unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    let ev_60 = pleb::transport::HttpCacheEvidence {
        etag: Some("\"hl1\"".to_string()),
        cache_control: vec!["max-age=60".to_string()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    assert!(cache
        .store(
            gen_snap,
            None,
            &key_hl,
            &pleb::policy::PageCacheStoreInput {
                request_url: "https://cas.example.com/header-light".to_string(),
                final_url: "https://cas.example.com/header-light".to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".to_string()),
                strategy: "http1".to_string(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"HEADER_LIGHT",
            },
            &ev_60,
            2_000,
        )
        .unwrap());
    let (pleb::policy::PageCacheLookup::Stale(stale_hl), _) =
        cache.lookup_with_generation(&key_hl, 2_070)
    else {
        panic!("expected stale entry at t=2070");
    };
    let bare_304 = pleb::transport::HttpCacheEvidence {
        cache_evidence_complete: true,
        ..Default::default()
    };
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
    let key_cap = pleb::policy::PageCacheKey::build(
        &url::Url::parse("https://cas.example.com/max-ttl-cap").unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    let ev_7200 = pleb::transport::HttpCacheEvidence {
        etag: Some("\"cap1\"".to_string()),
        cache_control: vec!["max-age=7200".to_string()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    assert!(cache
        .store(
            gen_snap,
            None,
            &key_cap,
            &pleb::policy::PageCacheStoreInput {
                request_url: "https://cas.example.com/max-ttl-cap".to_string(),
                final_url: "https://cas.example.com/max-ttl-cap".to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".to_string()),
                strategy: "http1".to_string(),
                content_outcome: pleb::fetch::ContentOutcome::Complete,
                body: b"CAP_7200",
            },
            &ev_7200,
            3_000,
        )
        .unwrap());
    let (pleb::policy::PageCacheLookup::Stale(stale_cap), _) =
        cache.lookup_with_generation(&key_cap, 6_601)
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

    server.abort();
}

#[tokio::test]
async fn wave3_crawl_map_fetch_page_cache_reuse_markdown_mirror_and_leaves() {
    let index_hits = Arc::new(AtomicUsize::new(0));
    let child_hits = Arc::new(AtomicUsize::new(0));
    let mirror_html_hits = Arc::new(AtomicUsize::new(0));
    let mirror_md_hits = Arc::new(AtomicUsize::new(0));
    let nav_child_hits = Arc::new(AtomicUsize::new(0));
    let pdf_hits = Arc::new(AtomicUsize::new(0));
    let csv_hits = Arc::new(AtomicUsize::new(0));

    let pdf_bytes = Arc::new(build_minimal_text_pdf(&[
        "Spec cover summary page.",
        "Page two governing latency SLA: PDF_LEAF_EVIDENCE_4419.",
    ]));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let idx_h = Arc::clone(&index_hits);
    let ch_h = Arc::clone(&child_hits);
    let mh_h = Arc::clone(&mirror_html_hits);
    let mm_h = Arc::clone(&mirror_md_hits);
    let nc_h = Arc::clone(&nav_child_hits);
    let p_h = Arc::clone(&pdf_hits);
    let c_h = Arc::clone(&csv_hits);
    let pdf_srv = Arc::clone(&pdf_bytes);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let idx_h = Arc::clone(&idx_h);
            let ch_h = Arc::clone(&ch_h);
            let mh_h = Arc::clone(&mh_h);
            let mm_h = Arc::clone(&mm_h);
            let nc_h = Arc::clone(&nc_h);
            let p_h = Arc::clone(&p_h);
            let c_h = Arc::clone(&c_h);
            let pdf_srv = Arc::clone(&pdf_srv);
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

                let cacheable = |ct: &str, body: &[u8]| -> Vec<u8> {
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                };

                let resp = match path {
                    "/index" => {
                        idx_h.fetch_add(1, Ordering::SeqCst);
                        cacheable(
                            "text/html; charset=utf-8",
                            b"<!doctype html><html><head><title>Docs Index</title></head><body><main>\
                              <h1>Docs Index</h1>\
                              <a href=\"/guide\">Cacheable Guide</a>\
                              <a href=\"/spec.pdf\">Architecture PDF</a>\
                              <a href=\"/metrics.csv\">Metrics CSV</a>\
                              </main></body></html>",
                        )
                    }
                    "/guide" => {
                        ch_h.fetch_add(1, Ordering::SeqCst);
                        cacheable(
                            "text/html; charset=utf-8",
                            b"<!doctype html><html><head><title>Guide</title></head><body><main>\
                              <h1>Cacheable Guide</h1><p>Shared representation across map, crawl, and fetch.</p>\
                              </main></body></html>",
                        )
                    }
                    "/mirror-index" => {
                        mh_h.fetch_add(1, Ordering::SeqCst);
                        cacheable(
                            "text/html; charset=utf-8",
                            b"<!doctype html><html><head><title>Mirror Page</title>\
                              <link rel=\"alternate\" type=\"text/markdown\" href=\"/mirror-index.md\">\
                              </head><body><nav><a href=\"/nav-only-child\">Sidebar Nav Child</a></nav>\
                              <main><p>HTML shell with sidebar navigation.</p></main></body></html>",
                        )
                    }
                    "/mirror-index.md" => {
                        mm_h.fetch_add(1, Ordering::SeqCst);
                        cacheable(
                            "text/markdown; charset=utf-8",
                            b"# Clean Mirror Content\n\nMirror body deliberately omits sidebar nav links.\n",
                        )
                    }
                    "/nav-only-child" => {
                        nc_h.fetch_add(1, Ordering::SeqCst);
                        cacheable(
                            "text/html; charset=utf-8",
                            b"<!doctype html><html><head><title>Nav Child</title></head><body><main>\
                              <p>Discovered exclusively from navigational HTML before Markdown mirror substitution.</p>\
                              </main></body></html>",
                        )
                    }
                    "/spec.pdf" => {
                        p_h.fetch_add(1, Ordering::SeqCst);
                        cacheable("application/pdf", &pdf_srv)
                    }
                    "/metrics.csv" => {
                        c_h.fetch_add(1, Ordering::SeqCst);
                        cacheable(
                            "text/csv; charset=utf-8",
                            b"region,p99_ms\nus-west,37\neu-central,52\n",
                        )
                    }
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_vec(),
                };
                let _ = socket.write_all(&resp).await;
            });
        }
    });

    let dir = TempStateDir::new();
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        use_daemon: false,
        allow_local_page_cache_for_tests: true,
        no_web_bot_auth: true,
        pdf_worker_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        ..Default::default()
    })
    .unwrap();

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
    assert_eq!(index_hits.load(Ordering::SeqCst), 1);
    assert_eq!(child_hits.load(Ordering::SeqCst), 1);
    assert_eq!(pdf_hits.load(Ordering::SeqCst), 0);
    assert_eq!(csv_hits.load(Ordering::SeqCst), 0);
    assert_eq!(map_res.document_leaves.len(), 2);
    assert_eq!(map_res.document_leaves[0].kind, DocumentLeafKind::Pdf);
    assert_eq!(map_res.document_leaves[1].kind, DocumentLeafKind::Csv);

    let crawl_res = crawl(
        &ctx,
        &format!("{base}/index"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 10,
            respect_robots: false,
            ..Default::default()
        },
    )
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
    assert_eq!(index_hits.load(Ordering::SeqCst), 1);
    assert_eq!(child_hits.load(Ordering::SeqCst), 1);
    assert_eq!(pdf_hits.load(Ordering::SeqCst), 0);
    assert_eq!(csv_hits.load(Ordering::SeqCst), 0);

    let follow_guide = fetch_document(&ctx, &format!("{base}/guide"), &FetchOptions::default())
        .await
        .unwrap();
    assert!(
        follow_guide.cached,
        "follow-up fetch must hit shared page-cache"
    );
    assert_eq!(child_hits.load(Ordering::SeqCst), 1);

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
    assert_eq!(pdf_hits.load(Ordering::SeqCst), 1);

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
    assert_eq!(csv_hits.load(Ordering::SeqCst), 1);

    // 3. Opt-in `include_document_leaves: true` reads PDF + CSV directly inside crawl (hitting cache!).
    let crawl_with_leaves = crawl(
        &ctx,
        &format!("{base}/index"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 10,
            respect_robots: false,
            include_document_leaves: true,
            ..Default::default()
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
    assert_eq!(pdf_hits.load(Ordering::SeqCst), 1);
    assert_eq!(csv_hits.load(Ordering::SeqCst), 1);

    // 4. Navigational HTML links are preserved during Markdown mirror negotiation.
    let mirror_crawl = crawl(
        &ctx,
        &format!("{base}/mirror-index"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 5,
            respect_robots: false,
            ..Default::default()
        },
    )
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
    assert_eq!(mirror_html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_md_hits.load(Ordering::SeqCst), 1);
    assert_eq!(nav_child_hits.load(Ordering::SeqCst), 1);

    // Follow-up fetch of /mirror-index hits cached markdown_mirror with zero extra origin reads.
    let mirror_follow = fetch_document(
        &ctx,
        &format!("{base}/mirror-index"),
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(mirror_follow.cached);
    assert_eq!(mirror_follow.strategy, "markdown_mirror");
    assert_eq!(mirror_html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_md_hits.load(Ordering::SeqCst), 1);

    let mirror_url = format!("{base}/mirror-index");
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

    server.abort();
}

#[tokio::test]
async fn wave3_crawl_cache_inverse_security_guards() {
    let no_store_hits = Arc::new(AtomicUsize::new(0));
    let set_cookie_redir_hits = Arc::new(AtomicUsize::new(0));
    let robots_target_hits = Arc::new(AtomicUsize::new(0));
    let auth_page_hits = Arc::new(AtomicUsize::new(0));
    let disallow_robots = Arc::new(AtomicBool::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let localhost_base = format!("http://localhost:{port}");

    let ns_h = Arc::clone(&no_store_hits);
    let sc_h = Arc::clone(&set_cookie_redir_hits);
    let rt_h = Arc::clone(&robots_target_hits);
    let ap_h = Arc::clone(&auth_page_hits);
    let dis_r = Arc::clone(&disallow_robots);
    let base_srv = base.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let ns_h = Arc::clone(&ns_h);
            let sc_h = Arc::clone(&sc_h);
            let rt_h = Arc::clone(&rt_h);
            let ap_h = Arc::clone(&ap_h);
            let dis_r = Arc::clone(&dis_r);
            let base_srv = base_srv.clone();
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
                    "/robots.txt" => {
                        let body = if dis_r.load(Ordering::SeqCst) {
                            "User-agent: *\nDisallow: /robots-guarded\n"
                        } else {
                            "User-agent: *\nAllow: /\n"
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/no-store" => {
                        let n = ns_h.fetch_add(1, Ordering::SeqCst) + 1;
                        let body = format!(
                            "<html><body><main><p>No-store generation {n}</p></main></body></html>"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/cookie-redirect" => {
                        sc_h.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {base_srv}/cookie-target\r\nSet-Cookie: sid=ephemeral; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    }
                    "/cookie-target" => {
                        let body = "<html><body><main><p>Redirect target after Set-Cookie hop.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/alias" => "HTTP/1.1 302 Found\r\nLocation: /robots-guarded-hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/robots-guarded-hop" => "HTTP/1.1 302 Found\r\nLocation: /cookie-target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/robots-guarded" => {
                        rt_h.fetch_add(1, Ordering::SeqCst);
                        let body = "<html><body><main><p>Robots-checked cached body.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/auth-only" => {
                        ap_h.fetch_add(1, Ordering::SeqCst);
                        let body = "<html><body><main><p>Private authenticated payload.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);

    // 1. `no-store` is never served from cache across crawl -> fetch.
    let ns_crawl = crawl(
        &ctx,
        &format!("{base}/no-store"),
        CrawlOptions {
            max_depth: 0,
            max_pages: 1,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!ns_crawl.pages[0].cached);
    let ns_fetch = fetch_document(
        &ctx,
        &format!("{base}/no-store"),
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!ns_fetch.cached);
    assert_eq!(no_store_hits.load(Ordering::SeqCst), 2);

    // 2. Redirect hop with Set-Cookie never admits entry to page-cache.
    let sc_crawl = crawl(
        &ctx,
        &format!("{base}/cookie-redirect"),
        CrawlOptions {
            max_depth: 0,
            max_pages: 1,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!sc_crawl.pages[0].cached);
    let sc_fetch = fetch_document(
        &ctx,
        &format!("{base}/cookie-redirect"),
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!sc_fetch.cached);
    assert_eq!(set_cookie_redir_hits.load(Ordering::SeqCst), 2);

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
        CrawlOptions {
            max_depth: 0,
            max_pages: 1,
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(rg_crawl.pages.len(), 1);
    assert_eq!(robots_target_hits.load(Ordering::SeqCst), 1);

    disallow_robots.store(true, Ordering::SeqCst);
    let err = fetch_document(
        &ctx,
        &alias,
        &FetchOptions {
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, FetchError::RobotsDisallowed { url, .. } if url.ends_with("/robots-guarded-hop")),
        "expected RobotsDisallowed on /robots-guarded-hop, got {err:?}"
    );
    let blocked = fetch_document(
        &ctx,
        &format!("{base}/robots-guarded"),
        &FetchOptions {
            respect_robots: true,
            ..Default::default()
        },
    )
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
    let auth_ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: auth_dir.path().to_path_buf(),
            use_daemon: false,
            allow_local_page_cache_for_tests: true,
            no_web_bot_auth: true,
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();
    let a1 = crawl(
        &auth_ctx,
        &format!("{localhost_base}/auth-only"),
        CrawlOptions {
            max_depth: 0,
            max_pages: 1,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!a1.pages[0].cached);
    let a2 = fetch_document(
        &auth_ctx,
        &format!("{localhost_base}/auth-only"),
        &FetchOptions {
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!a2.cached);
    assert_eq!(auth_page_hits.load(Ordering::SeqCst), 2);
    let stats = page_cache_stats(auth_dir.path());
    assert_eq!(
        stats.entries, 0,
        "authenticated crawl must write zero page-cache entries"
    );

    server.abort();
}

#[test]
fn refresh_304_declines_only_for_a_live_cacheable_revision() {
    use pleb::policy::page_cache::Refresh304Outcome;
    use pleb::policy::{PageCache, PageCacheLookup, PageCacheStoreInput};
    use pleb::transport::HttpCacheEvidence;

    let state = TempStateDir::new();
    let cache = PageCache::new(state.path().to_path_buf());
    let key = "a".repeat(64);
    let generation = cache.current_generation();
    let mut input = PageCacheStoreInput {
        request_url: "https://example.com/document".into(),
        final_url: "https://example.com/document".into(),
        extract_base_url: None,
        navigational_links: None,
        status_code: 200,
        content_type: Some("text/markdown".into()),
        strategy: "reqwest".into(),
        content_outcome: ContentOutcome::Complete,
        body: b"old body",
    };
    let original = HttpCacheEvidence {
        etag: Some("\"original\"".into()),
        cache_control: vec!["no-cache".into()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    let cacheable_304 = HttpCacheEvidence {
        cache_control: vec!["max-age=3600".into()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    let disqualifying_304 = HttpCacheEvidence {
        cache_control: vec!["no-store".into()],
        ..cacheable_304.clone()
    };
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
    use crate::common::{initialize_request, page_meta, page_text, page_texts, send_rpc};
    use pleb::policy::page_cache::{now_unix_secs, PageCacheKey, PageCacheStoreInput};
    use serde_json::json;
    use tokio::io::BufReader;
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let context = || {
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_owned(),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap()
    };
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
            cli.page_cache.current_generation(),
            None,
            &key,
            &PageCacheStoreInput {
                request_url: url.into(),
                final_url: url.into(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "cronet".into(),
                content_outcome: ContentOutcome::Complete,
                body: body.as_bytes(),
            },
            &pleb::transport::HttpCacheEvidence {
                cache_evidence_complete: true,
                anonymous_cache_request: true,
                verified_public_egress: verified,
                markdown_discovery_checked: true,
                vary: vec!["Authorization, Accept-Encoding".into()],
                ..Default::default()
            },
            now_unix_secs()
        )
        .unwrap());
    drop(cli);

    // Replay through the actual CLI, then through both MCP request shapes.
    let batch = |flags: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_NO_HOME_CEF", "1")
            .arg("--state-dir")
            .arg(dir.path())
            .args(["fetch", "--no-daemon"])
            .args(flags)
            .args([url, &format!("{url}#again")])
            .output()
            .unwrap();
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

    let (mut input, server_in) = tokio::io::duplex(8192);
    let (server_out, output) = tokio::io::duplex(8192);
    let mut output = BufReader::new(output);
    let server = tokio::spawn(pleb::mcp::serve_io(
        Arc::new(context()),
        BufReader::new(server_in),
        server_out,
    ));
    send_rpc(
        &mut input,
        &mut output,
        &initialize_request(1, "2025-06-18"),
    )
    .await;
    for args in [json!({"url":url}), json!({"urls":[url]})] {
        let reply = send_rpc(&mut input, &mut output, &json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{"name":"pleb_fetch","arguments":args}
        })).await;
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
            json!({"focus":"absent"}),
            json!({"outline":true}),
            json!({"sections":["missing"]}),
        ] {
            let mut args = json!({"urls":[url],"max_bytes":8});
            args.as_object_mut()
                .unwrap()
                .extend(projection.as_object().unwrap().clone());
            let reply=send_rpc(&mut input,&mut output,&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"pleb_fetch","arguments":args}})).await;
            let entry = &page_meta(&reply["result"])["items"][0];
            assert!(
                entry["truncated"] == true && entry.get("next_offset").is_none(),
                "{reply}"
            );
            assert!(!reply.to_string().contains("next_offset"));
        }
    }
    drop(input);
    server.await.unwrap().unwrap();
}

#[test]
fn page_cache_rejects_v2_future_v99_and_corrupted_records_to_safe_miss() {
    use pleb::fetch::sha256_hex;
    use pleb::policy::page_cache::AcceptClass;
    use pleb::policy::{PageCache, PageCacheKey, PageCacheLookup};
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new();
    let cache_dir = dir.path().join("page-cache");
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
        std::fs::write(&entry_path, &payload).unwrap();
        std::fs::set_permissions(&entry_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    };

    // 1. Legacy schema_version 2, 3, 4, and 5 records fail safely to Miss (v6 invalidated pre-br entries).
    let body = b"<html><body>old legacy record</body></html>";
    let mut legacy_hdr = serde_json::json!({
        "schema_version": 2,
        "revision": 1,
        "key_hex": key_hex,
        "request_url": url.as_str(),
        "final_url": url.as_str(),
        "status_code": 200,
        "strategy": "reqwest",
        "content_outcome": "complete",
        "etag": "\"legacy\"",
        "body_len": body.len(),
        "body_sha256": sha256_hex(body),
        "stored_at_unix": 1000,
        "expires_at_unix": 9999999999u64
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
    let evidence = pleb::transport::HttpCacheEvidence {
        cache_control: vec!["max-age=600".to_string()],
        cache_evidence_complete: true,
        ..Default::default()
    };
    let stored = pleb::policy::PageCacheStoreInput {
        request_url: url.to_string(),
        final_url: url.to_string(),
        extract_base_url: None,
        navigational_links: None,
        status_code: 200,
        content_type: Some("text/html".to_string()),
        strategy: "http1".to_string(),
        content_outcome: pleb::fetch::ContentOutcome::Complete,
        body,
    };
    let generation = cache.current_generation();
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
        std::fs::write(&entry_path, damaged).unwrap();
        std::fs::set_permissions(&entry_path, std::fs::Permissions::from_mode(0o600)).unwrap();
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

    let md_hits_c = Arc::clone(&md_hits);
    let html_hits_c = Arc::clone(&html_hits);
    let saw_md_val_c = Arc::clone(&saw_validators_on_md_reval);
    let saw_html_val_c = Arc::clone(&saw_validators_on_html_fallback);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let md_hits = Arc::clone(&md_hits_c);
            let html_hits = Arc::clone(&html_hits_c);
            let saw_md_val = Arc::clone(&saw_md_val_c);
            let saw_html_val = Arc::clone(&saw_html_val_c);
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
                if path != "/article" {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let lower = req.to_ascii_lowercase();
                let wants_md = lower
                    .lines()
                    .any(|line| line.starts_with("accept:") && line.contains("text/markdown"));
                let has_ims = lower
                    .lines()
                    .any(|line| line.starts_with("if-modified-since:"));
                let has_inm = lower.lines().any(|line| line.starts_with("if-none-match:"));

                let resp = if wants_md {
                    let hit = md_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    if hit == 1 {
                        let md = "# Stale Negotiated Markdown\n\nCached markdown variant.";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nVary: Accept\r\nCache-Control: max-age=0\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\nETag: \"md-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            md.len(),
                            md
                        )
                    } else {
                        if has_ims || has_inm {
                            saw_md_val.store(true, Ordering::SeqCst);
                        }
                        "HTTP/1.1 406 Not Acceptable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    }
                } else {
                    html_hits.fetch_add(1, Ordering::SeqCst);
                    if has_ims || has_inm {
                        saw_html_val.store(true, Ordering::SeqCst);
                        // Simulate origin honoring erroneous conditional validators with 304.
                        "HTTP/1.1 304 Not Modified\r\nVary: Accept\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        let html = "<!doctype html><html><head><title>Fresh HTML</title></head><body><main><h1>Fresh HTML Fallback</h1><p>Returned after 406 without stale validators.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nVary: Accept\r\nCache-Control: max-age=60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        )
                    }
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let url = format!("http://{addr}/article");
    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        source: pleb::policy::SourceMode::Negotiate,
        ..Default::default()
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

    server.abort();
}

#[tokio::test]
async fn redirect_hop_freshness_bounds_and_stale_redirect_origin_revalidation() {
    use pleb::policy::page_cache::{now_unix_secs, AcceptClass};
    use pleb::policy::{PageCacheKey, PageCacheLookup};

    let latest_points_to_v2 = Arc::new(AtomicBool::new(false));
    let latest_short_points_to_v2 = Arc::new(AtomicBool::new(false));
    let latest_zero_points_to_v2 = Arc::new(AtomicBool::new(false));
    let latest_delayed_points_to_v2 = Arc::new(AtomicBool::new(false));
    let latest_hits = Arc::new(AtomicUsize::new(0));
    let latest_short_hits = Arc::new(AtomicUsize::new(0));
    let latest_delayed_hits = Arc::new(AtomicUsize::new(0));
    let v1_hits = Arc::new(AtomicUsize::new(0));
    let v1_slow_hits = Arc::new(AtomicUsize::new(0));
    let v1_conditional_hits = Arc::new(AtomicUsize::new(0));
    let v2_hits = Arc::new(AtomicUsize::new(0));
    let v2_fast_hits = Arc::new(AtomicUsize::new(0));

    let lp2_s = Arc::clone(&latest_points_to_v2);
    let lsp2_s = Arc::clone(&latest_short_points_to_v2);
    let lzp2_s = Arc::clone(&latest_zero_points_to_v2);
    let ldp2_s = Arc::clone(&latest_delayed_points_to_v2);
    let lh_s = Arc::clone(&latest_hits);
    let lsh_s = Arc::clone(&latest_short_hits);
    let ldh_s = Arc::clone(&latest_delayed_hits);
    let v1h_s = Arc::clone(&v1_hits);
    let v1sh_s = Arc::clone(&v1_slow_hits);
    let v1ch_s = Arc::clone(&v1_conditional_hits);
    let v2h_s = Arc::clone(&v2_hits);
    let v2fh_s = Arc::clone(&v2_fast_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let lp2 = Arc::clone(&lp2_s);
            let lsp2 = Arc::clone(&lsp2_s);
            let lzp2 = Arc::clone(&lzp2_s);
            let ldp2 = Arc::clone(&ldp2_s);
            let lh = Arc::clone(&lh_s);
            let lsh = Arc::clone(&lsh_s);
            let ldh = Arc::clone(&ldh_s);
            let v1h = Arc::clone(&v1h_s);
            let v1sh = Arc::clone(&v1sh_s);
            let v1ch = Arc::clone(&v1ch_s);
            let v2h = Arc::clone(&v2h_s);
            let v2fh = Arc::clone(&v2fh_s);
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
                let lower = req.to_ascii_lowercase();
                let has_inm = lower.lines().any(|l| l.starts_with("if-none-match:"));

                let resp = match path {
                    "/latest" => {
                        lh.fetch_add(1, Ordering::SeqCst);
                        let loc = if lp2.load(Ordering::SeqCst) {
                            "/v2"
                        } else {
                            "/v1-no-cache"
                        };
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nCache-Control: no-cache\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    }
                    "/latest-zero" => {
                        let loc = if lzp2.load(Ordering::SeqCst) {
                            "/v2"
                        } else {
                            "/v1-zero"
                        };
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nCache-Control: max-age=0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    }
                    "/latest-short" => {
                        lsh.fetch_add(1, Ordering::SeqCst);
                        let loc = if lsp2.load(Ordering::SeqCst) {
                            "/v2"
                        } else {
                            "/v1-short"
                        };
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nCache-Control: max-age=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    }
                    "/latest-delayed" => {
                        ldh.fetch_add(1, Ordering::SeqCst);
                        let loc = if ldp2.load(Ordering::SeqCst) {
                            "/v2-fast"
                        } else {
                            "/v1-slow"
                        };
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nCache-Control: max-age=2, must-revalidate\r\nAge: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    }
                    "/v1-slow" => {
                        v1sh.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                        let body = "<html><head><title>Release V1 Slow</title></head><body><main><h1>Release V1 Slow</h1><p>Slow version one body.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=600\r\nETag: \"v1-slow\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/v2-fast" => {
                        v2fh.fetch_add(1, Ordering::SeqCst);
                        let body = "<html><head><title>Release V2 Fast</title></head><body><main><h1>Release V2 Fast</h1><p>Fast version two body.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=600\r\nETag: \"v2-fast\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/v1-no-cache" | "/v1-zero" | "/v1-short" => {
                        v1h.fetch_add(1, Ordering::SeqCst);
                        if has_inm {
                            v1ch.fetch_add(1, Ordering::SeqCst);
                            "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nCache-Control: public, max-age=600\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            let body = "<html><head><title>Release V1</title></head><body><main><h1>Release V1</h1><p>Old version one body.</p></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=600\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        }
                    }
                    "/v2" => {
                        v2h.fetch_add(1, Ordering::SeqCst);
                        let body = "<html><head><title>Release V2</title></head><body><main><h1>Release V2</h1><p>New version two body.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=600\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = TempStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        respect_robots: false,
        ..Default::default()
    };

    // Case 1: `/latest` -> 302 Cache-Control: no-cache -> `/v1-no-cache` (200 max-age=600, ETag "v1").
    // Must not cache `/v1-no-cache` as fresh under `/latest`; switching `/latest` -> `/v2` returns `/v2`.
    let latest_url = format!("http://{addr}/latest");
    let first = fetch_document(&ctx, &latest_url, &opts).await.unwrap();
    assert!(!first.cached);
    assert!(first.final_url.ends_with("/v1-no-cache"));
    assert!(first.content.contains("Old version one body."));

    let latest_key =
        PageCacheKey::build(&url::Url::parse(&latest_url).unwrap(), AcceptClass::Html).key_hex();
    assert!(
        matches!(
            ctx.page_cache.lookup(&latest_key, now_unix_secs()),
            PageCacheLookup::Miss
        ),
        "no-cache redirect hop must prevent admitting /v1 under /latest"
    );

    latest_points_to_v2.store(true, Ordering::SeqCst);
    let second = fetch_document(&ctx, &latest_url, &opts).await.unwrap();
    assert!(!second.cached);
    assert!(
        second.final_url.ends_with("/v2"),
        "expected /v2 after /latest switched, got {}",
        second.final_url
    );
    assert!(second.content.contains("New version two body."));
    assert_eq!(latest_hits.load(Ordering::SeqCst), 2);
    assert_eq!(v1_conditional_hits.load(Ordering::SeqCst), 0);

    // Case 2a: `/latest-zero` -> 302 Cache-Control: max-age=0 -> `/v1-zero` (200 max-age=600, ETag "v1").
    let latest_zero_url = format!("http://{addr}/latest-zero");
    let z1 = fetch_document(&ctx, &latest_zero_url, &opts).await.unwrap();
    assert!(z1.final_url.ends_with("/v1-zero"));
    let zero_key = PageCacheKey::build(
        &url::Url::parse(&latest_zero_url).unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    assert!(
        matches!(
            ctx.page_cache.lookup(&zero_key, now_unix_secs()),
            PageCacheLookup::Miss
        ),
        "max-age=0 redirect hop must prevent admitting /v1 under /latest-zero"
    );
    latest_zero_points_to_v2.store(true, Ordering::SeqCst);
    let z2 = fetch_document(&ctx, &latest_zero_url, &opts).await.unwrap();
    assert!(!z2.cached);
    assert!(
        z2.final_url.ends_with("/v2"),
        "expected /v2 after /latest-zero switched, got {}",
        z2.final_url
    );
    assert!(z2.content.contains("New version two body."));
    assert_eq!(v1_conditional_hits.load(Ordering::SeqCst), 0);

    // Case 2b: `/latest-short` -> 302 Cache-Control: max-age=1 -> `/v1-short` (200 max-age=600, ETag "v1").
    // Stored expiry is capped at 1s; once stale, next fetch MUST contact `/latest-short` (NOT `/v1-short`!)
    // so `/v1-short` returning 304 can never perpetuate the stale `/latest-short -> /v1-short` mapping.
    let latest_short_url = format!("http://{addr}/latest-short");
    let s1 = fetch_document(&ctx, &latest_short_url, &opts)
        .await
        .unwrap();
    assert!(!s1.cached);
    assert!(s1.final_url.ends_with("/v1-short"));

    let short_key = PageCacheKey::build(
        &url::Url::parse(&latest_short_url).unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    let stored_expires_at = match ctx.page_cache.lookup(&short_key, 0) {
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

    latest_short_points_to_v2.store(true, Ordering::SeqCst);
    let v1_hits_before = v1_hits.load(Ordering::SeqCst);
    while now_unix_secs() < stored_expires_at {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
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
    assert_eq!(latest_short_hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        v1_hits.load(Ordering::SeqCst),
        v1_hits_before,
        "stale redirected entry must never contact old /v1 target directly"
    );
    assert_eq!(v1_conditional_hits.load(Ordering::SeqCst), 0);
    assert_eq!(v2_hits.load(Ordering::SeqCst), 3);

    // Case 3: `/latest-delayed` returns 302 `Cache-Control: max-age=2, must-revalidate` + `Age: 1`
    // (1s remaining lifetime) pointing to `/v1-slow`, which sleeps 1200ms before returning 200 OK.
    // The elapsed destination fetch time exhausts the redirect's absolute deadline, so `/v1-slow`
    // MUST NOT be admitted and an immediate follow-up after switching to `/v2-fast` returns `/v2-fast`.
    let latest_delayed_url = format!("http://{addr}/latest-delayed");
    let d1 = fetch_document(&ctx, &latest_delayed_url, &opts)
        .await
        .unwrap();
    assert!(!d1.cached);
    assert!(d1.final_url.ends_with("/v1-slow"));
    assert!(d1.content.contains("Slow version one body."));

    let delayed_key = PageCacheKey::build(
        &url::Url::parse(&latest_delayed_url).unwrap(),
        AcceptClass::Html,
    )
    .key_hex();
    assert!(
        matches!(
            ctx.page_cache.lookup(&delayed_key, now_unix_secs()),
            PageCacheLookup::Miss
        ),
        "slow destination exhausting redirect's absolute deadline must prevent admitting /v1-slow"
    );

    latest_delayed_points_to_v2.store(true, Ordering::SeqCst);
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
    assert_eq!(latest_delayed_hits.load(Ordering::SeqCst), 2);
    assert_eq!(v1_slow_hits.load(Ordering::SeqCst), 1);
    assert_eq!(v2_fast_hits.load(Ordering::SeqCst), 1);

    server.abort();
}

#[test]
fn multi_hop_monotonic_reduction_and_three_custody_owners_stay_independent() {
    use pleb::calendar::parse_http_date_unix;
    use pleb::http_evidence::{
        classify_hop_evidence_refusal, classify_single_hop_refusal, explicit_hop_deadline_unix,
        HttpCacheEvidence, PublicCaptureRefusal,
    };
    use pleb::policy::page_cache::{
        evaluate_admission_expiry, PageCache, PageCacheKey, PageCacheStoreInput,
    };
    use pleb::policy::PageCacheLookup;

    // 1. Three-hop monotonic reduction with fixed receipt times, combined Set-Cookie + no-store,
    //    invalid directives, clipped headers, missing Date, and differing validators across hops.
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
            "https://example.org/step3",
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

    // 2. Verify all three custody owners remain independent over identical HttpCacheEvidence:
    //    (a) `no-cache` without validator: public capture admits, page_cache refuses, digest buffer admits.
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
            30_000,
        ),
        None
    );
    assert!(!no_cache_no_validator.has_no_store_any_hop());

    //    (b) `private, max-age=60` + `Set-Cookie` (without `no-store`):
    //        public capture refuses, page_cache refuses, digest buffer admits.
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
            30_000,
        ),
        None
    );
    assert!(!private_cookie.has_no_store_any_hop());

    //    (c) Final 304 introducing `no-store` evicts stale disk entry instead of refreshing.
    let dir = TempStateDir::new();
    let cache = PageCache::new(dir.path().to_path_buf());
    let url = url::Url::parse("https://example.org/final-304").unwrap();
    let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
    let mut initial = HttpCacheEvidence::hop_accumulator(true);
    initial.capture_header_at("Cache-Control", "public, max-age=10", 40_000);
    initial.capture_header_at("ETag", "\"v1\"", 40_000);
    assert!(cache
        .store(
            cache.current_generation(),
            None,
            &key,
            &PageCacheStoreInput {
                request_url: url.to_string(),
                final_url: url.to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "http1".into(),
                content_outcome: ContentOutcome::Complete,
                body: b"<html>v1</html>",
            },
            &initial,
            40_000,
        )
        .unwrap());
    let (PageCacheLookup::Stale(stale), gen) = cache.lookup_with_generation(&key, 40_020) else {
        panic!("expected stale entry with ETag");
    };
    let mut final_304 = HttpCacheEvidence::hop_accumulator(true);
    final_304.capture_header_at("Cache-Control", "no-store", 40_020);
    assert!(matches!(
        cache
            .refresh_on_304_with_admission(gen, &key, stale, &final_304, 40_020, true)
            .unwrap(),
        pleb::policy::page_cache::Refresh304Outcome::Unusable
    ));
    assert!(matches!(cache.lookup(&key, 40_020), PageCacheLookup::Miss));
}

#[tokio::test(flavor = "current_thread")]
async fn page_cache_async_offloading_does_not_stall_tokio_and_shared_locks_allow_concurrent_readers(
) {
    use pleb::fs_private::{acquire_private_lock, acquire_private_lock_shared};
    use pleb::http_evidence::HttpCacheEvidence;
    use pleb::policy::page_cache::{now_unix_secs, PageCache, PageCacheKey, PageCacheStoreInput};
    use pleb::policy::PageCacheLookup;
    use std::time::Duration;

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
            cache.current_generation(),
            None,
            &key,
            &PageCacheStoreInput {
                request_url: url.to_string(),
                final_url: url.to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "http1".into(),
                content_outcome: ContentOutcome::Complete,
                body: b"<html><body><main><p>Concurrent cache body</p></main></body></html>",
            },
            &ev,
            now,
        )
        .unwrap());

    let lock_path = dir.path().join("page-cache.lock");

    // 1. Hold an exclusive lock on `page-cache.lock` to simulate slow blocking disk I/O.
    //    Because this test runs on a `current_thread` Tokio runtime, any inline blocking
    //    flock on the async thread would freeze concurrent tasks completely.
    let exclusive_lock = acquire_private_lock(&lock_path).unwrap();

    let cache_for_read = cache.clone();
    let key_for_read = key.clone();
    let blocked_lookup = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || cache_for_read.lookup(&key_for_read, now + 1))
            .await
            .unwrap()
    });

    let cache_for_write = cache.clone();
    let url2 = url::Url::parse("https://example.org/concurrent-2").unwrap();
    let key2 = PageCacheKey::build(&url2, AcceptClass::Html).key_hex();
    let ev_for_write = ev.clone();
    let key2_for_write = key2.clone();
    let gen_for_write = cache.current_generation();
    let blocked_store = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            cache_for_write.store(
                gen_for_write,
                None,
                &key2_for_write,
                &PageCacheStoreInput {
                    request_url: url2.to_string(),
                    final_url: url2.to_string(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/html".into()),
                    strategy: "http1".into(),
                    content_outcome: ContentOutcome::Complete,
                    body: b"<html>second</html>",
                },
                &ev_for_write,
                now,
            )
        })
        .await
        .unwrap()
    });

    // Independent Tokio task on the SAME single-threaded executor must keep making progress
    // while both `lookup_async` and `store_async` wait inside `spawn_blocking`.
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

    // 2. Shared read locks allow concurrent readers (including end-to-end cached fetch_document)
    //    while still serializing exclusive writers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let origin_hits_c = Arc::clone(&origin_hits);
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let hits = Arc::clone(&origin_hits_c);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let body = "<html><head><title>Shared Reader</title></head><body><main><p>Cached under shared read lock.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let ctx = cache_ctx(&dir);
    let fetch_url = format!("http://{addr}/shared-read");
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        respect_robots: false,
        ..Default::default()
    };
    let seeded = fetch_document(&ctx, &fetch_url, &opts).await.unwrap();
    assert!(!seeded.cached);
    assert_eq!(origin_hits.load(Ordering::SeqCst), 1);

    // Hold a shared lock on `page-cache.lock`: concurrent lookups AND cached `fetch_document`
    // must complete immediately without waiting for the shared lock to drop.
    let shared_lock = acquire_private_lock_shared(&lock_path).unwrap();

    let mut reader_handles = Vec::new();
    for _ in 0..8 {
        let cache = cache.clone();
        let key = key.clone();
        reader_handles.push(tokio::spawn(async move {
            tokio::task::spawn_blocking(move || cache.lookup_with_generation(&key, now + 1))
                .await
                .unwrap()
        }));
    }
    let cached_fetch = tokio::time::timeout(
        Duration::from_secs(5),
        fetch_document(&ctx, &fetch_url, &opts),
    )
    .await
    .expect("cached fetch_document must not block on another shared reader")
    .unwrap();
    assert!(cached_fetch.cached);
    assert_eq!(origin_hits.load(Ordering::SeqCst), 1);

    for handle in reader_handles {
        let (lookup, _) = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("concurrent shared-lock reader must not block")
            .unwrap();
        assert!(matches!(lookup, PageCacheLookup::Fresh(_)));
    }

    // Writers still wait for exclusive lock while a shared reader lock is held.
    let cache_for_writer = cache.clone();
    let url3 = url::Url::parse("https://example.org/concurrent-3").unwrap();
    let key3 = PageCacheKey::build(&url3, AcceptClass::Html).key_hex();
    let ev_for_writer = ev.clone();
    let gen_for_writer = cache.current_generation();
    let waiting_writer = tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            cache_for_writer.store(
                gen_for_writer,
                None,
                &key3,
                &PageCacheStoreInput {
                    request_url: url3.to_string(),
                    final_url: url3.to_string(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/html".into()),
                    strategy: "http1".into(),
                    content_outcome: ContentOutcome::Complete,
                    body: b"<html>third</html>",
                },
                &ev_for_writer,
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
    let record_path = dir
        .path()
        .join("page-cache")
        .join(format!("{key2}.plebcache"));
    let mut bytes = std::fs::read(&record_path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x55;
    std::fs::write(&record_path, &bytes).unwrap();

    let corrupt_handles: Vec<_> = (0..4)
        .map(|_| {
            let cache = cache.clone();
            let key2 = key2.clone();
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

    server.abort();
}
