use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::{clear_state_dir, RuntimeConfig, RuntimeContext};
use pleb::extract::ExtractOptions;
use pleb::fetch::{fetch_document, ContentOutcome, FetchError, FetchOptions};
use pleb::policy::page_cache::page_cache_stats;
use pleb::policy::RenderMode;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct HermeticStateDir(PathBuf);

impl HermeticStateDir {
    fn new() -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-w3-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for HermeticStateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cache_ctx(dir: &HermeticStateDir) -> RuntimeContext {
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
    let dir = HermeticStateDir::new();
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
                section: Some("Architecture".to_string()),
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
    let dir = HermeticStateDir::new();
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
                    "/redir-cookie" => "HTTP/1.1 302 Found\r\nLocation: /clean-target\r\nSet-Cookie: sid=abc; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/clean-target" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/no-store" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/private" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: private, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/vary-cookie" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: Cookie\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/vary-star" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: *\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    "/vary-accept" => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nVary: Accept, Accept-Encoding\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = format!("http://{addr}");
    let dir = HermeticStateDir::new();
    let ctx = cache_ctx(&dir);
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };

    for uncacheable in [
        "/redir-cookie",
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

    // Vary: Accept, Accept-Encoding IS cacheable.
    let v1 = fetch_document(&ctx, &format!("{base}/vary-accept"), &opts)
        .await
        .unwrap();
    assert!(!v1.cached);
    let hits_before = hits.load(Ordering::SeqCst);
    let v2 = fetch_document(&ctx, &format!("{base}/vary-accept"), &opts)
        .await
        .unwrap();
    assert!(v2.cached);
    assert_eq!(hits.load(Ordering::SeqCst), hits_before);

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
    let dir = HermeticStateDir::new();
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
