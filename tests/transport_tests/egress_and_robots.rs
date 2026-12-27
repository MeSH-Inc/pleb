//! S10 qualification suite: strict RFC 9309 `robots.txt` enforcement,
//! unified public-egress / SSRF refusal matrix, and zero-retry active-challenge guarantees.

use crate::common::{
    test_context, test_runtime_config, MockHttpResponse, MockHttpServer, TempStateDir,
};
use pleb::context::RuntimeContext;
use pleb::crawl::{crawl, map, CrawlOptions, MapOptions};
use pleb::fetch::{fetch_document, FetchError, FetchOptions, PublicFetchRequest};
use pleb::policy::robots::RobotsCache;
use pleb::policy::{is_local_or_private_host, BlockReason, RenderMode};
use pleb::transport::TransportClient;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn default_ctx(state: &TempStateDir, timeout_secs: u64) -> RuntimeContext {
    let mut cfg = test_runtime_config(state.path());
    cfg.timeout = Duration::from_secs(timeout_secs);
    RuntimeContext::new(cfg).unwrap()
}

async fn spawn_robots_server(mode: Arc<Mutex<String>>) -> MockHttpServer {
    MockHttpServer::spawn(move |req| {
        if req.path == "/robots.txt" {
            let cur = mode.lock().unwrap().clone();
            return match cur.as_str() {
                "drop" => MockHttpResponse::drop_socket(),
                "503" => MockHttpResponse::build("503 Service Unavailable", "", &[], b"unavailable"),
                "500" => MockHttpResponse::build("500 Internal Server Error", "", &[], b"error"),
                "429" => MockHttpResponse::build("429 Too Many Requests", "", &[("Retry-After", "60")], b"slow"),
                "403" => MockHttpResponse::build("403 Forbidden", "", &[], b"forbidden"),
                "404" => MockHttpResponse::build("404 Not Found", "", &[], b"not found"),
                "oversized" => MockHttpResponse::ok("text/plain", vec![b' '; 600 * 1024]),
                "allow" => MockHttpResponse::ok("text/plain", b"User-agent: *\nAllow: /\n"),
                _ => MockHttpResponse::ok("text/plain", b"User-agent: *\nDisallow: /blocked\n"),
            };
        }
        MockHttpResponse::html("<html><head><title>Doc</title></head><body><main><h1>Doc</h1><p>Allowed prose content.</p></main></body></html>")
    })
    .await
}

#[tokio::test]
async fn rfc9309_robots_fails_closed_on_429_5xx_network_and_oversized_and_allows_4xx() {
    let mode = Arc::new(Mutex::new("503".to_string()));
    let server = spawn_robots_server(Arc::clone(&mode)).await;
    let base = server.base_url();

    let state = TempStateDir::new();
    let ctx = test_context(&state);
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
            server.hits_for("/article"),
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
    assert_eq!(server.hits_for("/article"), 1);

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
    let before_robots = server.hits_for("/robots.txt");
    *mode.lock().unwrap() = "503".to_string();
    let fresh_state = TempStateDir::new();
    let fresh_ctx = test_context(&fresh_state);
    let ignored = fetch_document(
        &fresh_ctx,
        &format!("{base}/article"),
        &FetchOptions::default(),
    )
    .await
    .expect("respect_robots=false skips robots.txt");
    assert_eq!(ignored.status_code, 200);
    assert_eq!(server.hits_for("/robots.txt"), before_robots);
}

#[tokio::test]
async fn unified_public_egress_matrix_blocks_private_loopback_imds_and_userinfo_targets() {
    for host in [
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
    ] {
        assert!(
            is_local_or_private_host(host),
            "expected {host} to be classified local/private"
        );
    }

    let state = TempStateDir::new();
    let ctx = default_ctx(&state, 3);
    for target in [
        "http://127.0.0.1:8080/secret",
        "http://[::1]:8080/secret",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/admin",
        "http://printer.local/status",
        "https://user:pass@example.com/private",
        "file:///etc/passwd",
    ] {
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
    let server = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/cf" => MockHttpResponse::build(
            "403 Forbidden",
            "text/html",
            &[("CF-Mitigated", "challenge"), ("Server", "cloudflare")],
            b"<html><title>Just a moment...</title></html>",
        ),
        "/aws-challenge" => MockHttpResponse::build(
            "202 Accepted",
            "text/html",
            &[("x-amzn-waf-action", "challenge")],
            b"<html><title>AWS WAF Challenge</title></html>",
        ),
        _ => MockHttpResponse::build(
            "405 Method Not Allowed",
            "text/html",
            &[("x-amzn-waf-action", "captcha")],
            b"<html><title>Verify human</title></html>",
        ),
    })
    .await;

    let state = TempStateDir::new();
    let ctx = test_context(&state);

    let cf_err = fetch_document(&ctx, &server.url("/cf"), &FetchOptions::default())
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
        server.hit_count(),
        1,
        "Cloudflare challenge must fail fast on the first hit with zero retries"
    );

    let aws_chal_err = fetch_document(
        &ctx,
        &server.url("/aws-challenge"),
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
    assert_eq!(server.hit_count(), 2);

    let waf_err = fetch_document(&ctx, &server.url("/aws-waf"), &FetchOptions::default())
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
        server.hit_count(),
        3,
        "AWS WAF captcha challenge must fail fast on the first hit with zero retries"
    );
}
