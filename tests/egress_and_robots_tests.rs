//! S10 qualification suite: strict RFC 9309 `robots.txt` enforcement,
//! unified public-egress / SSRF refusal matrix, and zero-retry active-challenge guarantees.

mod common;

use common::TempStateDir;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::crawl::{crawl, map, CrawlOptions, MapOptions};
use pleb::fetch::{fetch_document, FetchError, FetchOptions, PublicFetchRequest};
use pleb::policy::robots::RobotsCache;
use pleb::policy::{is_local_or_private_host, BlockReason, RenderMode};
use pleb::transport::TransportClient;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_robots_server(
    robots_mode: Arc<Mutex<String>>,
    robots_hits: Arc<AtomicUsize>,
    page_hits: Arc<AtomicUsize>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mode = robots_mode.lock().unwrap().clone();
            let rh = Arc::clone(&robots_hits);
            let ph = Arc::clone(&page_hits);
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
                if path == "/robots.txt" {
                    rh.fetch_add(1, Ordering::SeqCst);
                    match mode.as_str() {
                        "drop" => return,
                        "503" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable")
                                .await;
                        }
                        "500" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror")
                                .await;
                        }
                        "429" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow")
                                .await;
                        }
                        "403" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nforbidden")
                                .await;
                        }
                        "404" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found")
                                .await;
                        }
                        "oversized" => {
                            let body = vec![b' '; 600 * 1024];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&body).await;
                        }
                        "allow" => {
                            let body = b"User-agent: *\nAllow: /\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                        _ => {
                            let body = b"User-agent: *\nDisallow: /blocked\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                    }
                    return;
                }
                ph.fetch_add(1, Ordering::SeqCst);
                let body = "<html><head><title>Doc</title></head><body><main><h1>Doc</h1><p>Allowed prose content.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn rfc9309_robots_fails_closed_on_429_5xx_network_and_oversized_and_allows_4xx() {
    let mode = Arc::new(Mutex::new("503".to_string()));
    let robots_hits = Arc::new(AtomicUsize::new(0));
    let page_hits = Arc::new(AtomicUsize::new(0));
    let base = spawn_robots_server(
        Arc::clone(&mode),
        Arc::clone(&robots_hits),
        Arc::clone(&page_hits),
    )
    .await;

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        timeout: Duration::from_secs(5),
        ..RuntimeConfig::default()
    })
    .unwrap();
    let respect_opts = FetchOptions {
        respect_robots: true,
        render: RenderMode::Cronet,
        ..FetchOptions::default()
    };

    // 1. 503, 500, 429, dropped TCP connection, and oversized (>512 KiB) robots.txt ALL fail closed
    //    (FetchError::RobotsDisallowed, exit 2) without touching the target page or poisoning cache.
    for failure_mode in ["503", "500", "429", "drop", "oversized"] {
        *mode.lock().unwrap() = failure_mode.to_string();
        let err = fetch_document(&ctx, &format!("{base}/article"), &respect_opts)
            .await
            .expect_err(&format!("robots.txt {failure_mode} must fail closed"));
        assert!(
            matches!(err, FetchError::RobotsDisallowed { .. }),
            "expected RobotsDisallowed for {failure_mode}, got: {err:?}"
        );
        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            page_hits.load(Ordering::SeqCst),
            0,
            "target page must not be fetched when robots.txt fails closed ({failure_mode})"
        );
    }

    // 2. Flipping to 200 Allow immediately succeeds on the SAME RuntimeContext (transient failures
    //    were NOT cached for the 1-hour TTL).
    *mode.lock().unwrap() = "allow".to_string();
    let ok = fetch_document(&ctx, &format!("{base}/article"), &respect_opts)
        .await
        .expect("recovered 200 robots.txt must immediately allow");
    assert_eq!(ok.status_code, 200);
    assert_eq!(page_hits.load(Ordering::SeqCst), 1);

    // 3. RFC 9309 §2.3.1.3: 403 and 404 (4xx other than 429) allow all.
    let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();
    for allow_status in ["403", "404"] {
        *mode.lock().unwrap() = allow_status.to_string();
        let cache = RobotsCache::new();
        assert!(
            cache.is_allowed(&client, &format!("{base}/anything")).await,
            "RFC 9309 {allow_status} must allow all"
        );
    }

    // 4. Default single-URL fetch (`respect_robots: false`) issues zero /robots.txt requests.
    let before_robots = robots_hits.load(Ordering::SeqCst);
    *mode.lock().unwrap() = "503".to_string();
    let fresh_state = TempStateDir::new();
    let fresh_ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: fresh_state.path().to_path_buf(),
        use_daemon: false,
        timeout: Duration::from_secs(5),
        ..RuntimeConfig::default()
    })
    .unwrap();
    let ignored = fetch_document(
        &fresh_ctx,
        &format!("{base}/article"),
        &FetchOptions::default(),
    )
    .await
    .expect("respect_robots=false skips robots.txt");
    assert_eq!(ignored.status_code, 200);
    assert_eq!(robots_hits.load(Ordering::SeqCst), before_robots);
}

#[tokio::test]
async fn unified_public_egress_matrix_blocks_private_loopback_imds_and_userinfo_targets() {
    let blocked_hosts = [
        "127.0.0.1",
        "localhost",
        "::1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "service.local",
        "metadata.internal",
    ];
    for host in blocked_hosts {
        assert!(
            is_local_or_private_host(host),
            "expected {host} to be classified local/private"
        );
    }

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        timeout: Duration::from_secs(3),
        ..RuntimeConfig::default()
    })
    .unwrap();

    let forbidden_urls = [
        "http://127.0.0.1:8080/secret",
        "http://[::1]:8080/secret",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/admin",
        "http://printer.local/status",
        "https://user:pass@example.com/private",
        "file:///etc/passwd",
    ];

    for target in forbidden_urls {
        assert!(
            PublicFetchRequest::new(&ctx, target, FetchOptions::default(), false).is_err(),
            "PublicFetchRequest must reject {target}"
        );
        let crawl_opts = CrawlOptions {
            public_only: true,
            ..CrawlOptions::default()
        };
        assert!(
            crawl(&ctx, target, crawl_opts).await.is_err(),
            "public crawl must reject {target}"
        );
        let map_opts = MapOptions {
            public_only: true,
            ..MapOptions::default()
        };
        assert!(
            map(&ctx, target, map_opts).await.is_err(),
            "public map must reject {target}"
        );
    }
}

#[tokio::test]
async fn active_challenge_fails_fast_with_single_origin_hit_and_zero_retries() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let h = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                h.fetch_add(1, Ordering::SeqCst);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = if path == "/cf" {
                    "HTTP/1.1 403 Forbidden\r\nCF-Mitigated: challenge\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: 45\r\nConnection: close\r\n\r\n<html><title>Just a moment...</title></html>"
                } else if path == "/aws-challenge" {
                    "HTTP/1.1 202 Accepted\r\nx-amzn-waf-action: challenge\r\nContent-Type: text/html\r\nContent-Length: 45\r\nConnection: close\r\n\r\n<html><title>AWS WAF Challenge</title></html>"
                } else {
                    "HTTP/1.1 405 Method Not Allowed\r\nx-amzn-waf-action: captcha\r\nContent-Type: text/html\r\nContent-Length: 38\r\nConnection: close\r\n\r\n<html><title>Verify human</title></html>"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        use_daemon: false,
        timeout: Duration::from_secs(5),
        ..RuntimeConfig::default()
    })
    .unwrap();

    let cf_err = fetch_document(&ctx, &format!("http://{addr}/cf"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(
        cf_err,
        FetchError::Challenge {
            block_reason: BlockReason::CloudflareChallenge,
            ..
        }
    ));
    assert_eq!(cf_err.exit_code(), 2);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "Cloudflare challenge must fail fast on the first hit with zero retries"
    );

    let aws_chal_err = fetch_document(
        &ctx,
        &format!("http://{addr}/aws-challenge"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        aws_chal_err,
        FetchError::Challenge {
            block_reason: BlockReason::BotChallenge,
            ..
        }
    ));
    assert_eq!(aws_chal_err.exit_code(), 2);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let waf_err = fetch_document(
        &ctx,
        &format!("http://{addr}/aws-waf"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        waf_err,
        FetchError::Challenge {
            block_reason: BlockReason::BotChallenge,
            ..
        }
    ));
    assert_eq!(waf_err.exit_code(), 2);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        3,
        "AWS WAF captcha challenge must fail fast on the first hit with zero retries"
    );

    server.abort();
}
