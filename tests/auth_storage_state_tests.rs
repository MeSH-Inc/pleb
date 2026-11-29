//! Observable isolation tests for Milestone 9 (`AuthenticatedRuntime`,
//! ephemeral HTTP backends, `Set-Cookie` rotation, anonymous `robots.txt`,
//! zero `state_dir` touch, private staging, diagnostic redaction, and crawl).

use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::crawl::{crawl, CrawlOptions};
use pleb::extract::{ExtractMode, OutputFormat};
use pleb::fetch::{fetch_document, fetch_raw, fetch_staged_asset, FetchOptions};
use pleb::transport::{RequestHeaderOptions, TransportClient};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/pleb-t-{}-m9-{tag}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn localhost_jar(cookies: serde_json::Value) -> PinnedCookieJar {
    let payload = serde_json::json!({ "cookies": cookies });
    let pin = CookieDomainPin::parse("localhost").unwrap();
    PinnedCookieJar::from_json_bytes(&serde_json::to_vec(&payload).unwrap(), pin).unwrap()
}

type RequestLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

async fn spawn_auth_test_server() -> (u16, RequestLog) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let log_srv = Arc::clone(&log);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let log_conn = Arc::clone(&log_srv);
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
                    .unwrap_or("/")
                    .to_string();
                let cookie_val = req.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("cookie")
                        .then(|| v.trim().to_string())
                });
                log_conn
                    .lock()
                    .unwrap()
                    .push((path.clone(), cookie_val.clone()));

                let cookie_str = cookie_val.as_deref().unwrap_or("");
                let resp = match path.as_str() {
                    "/robots.txt" => {
                        // Sets a trap cookie to verify robots.txt never pollutes the auth jar.
                        "HTTP/1.1 200 OK\r\n\
                         Set-Cookie: robots_trap=evil_1; Path=/\r\n\
                         Content-Type: text/plain\r\n\
                         Content-Length: 26\r\n\
                         Connection: close\r\n\r\n\
                         User-agent: *\nAllow: /\n"
                            .to_string()
                    }
                    "/start" => {
                        if cookie_str.contains("sid=init_secret_1") {
                            "HTTP/1.1 302 Found\r\n\
                             Location: /dashboard\r\n\
                             Set-Cookie: sid=rotated_secret_2; Path=/; HttpOnly\r\n\
                             Content-Length: 0\r\n\
                             Connection: close\r\n\r\n"
                                .to_string()
                        } else {
                            "HTTP/1.1 401 Unauthorized\r\n\
                             WWW-Authenticate: Bearer SENTINEL_AUTH_HEADER\r\n\
                             Content-Type: text/html\r\n\
                             Content-Length: 42\r\n\
                             Connection: close\r\n\r\n\
                             <html><body>Please sign in.</body></html>"
                                .to_string()
                        }
                    }
                    "/dashboard" => {
                        if cookie_str.contains("sid=rotated_secret_2")
                            && !cookie_str.contains("robots_trap")
                        {
                            let html = "<!doctype html><html><head><title>Vault</title></head>\
                                <body><main><h1>Authenticated Vault</h1>\
                                <p>Private quarterly ledger verified with rotated session.</p>\
                                <a href=\"/page2\">Page Two</a></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\n\
                                 Set-Cookie: step=two; Path=/\r\n\
                                 Content-Type: text/html; charset=utf-8\r\n\
                                 Content-Length: {}\r\n\
                                 Connection: close\r\n\r\n{}",
                                html.len(),
                                html
                            )
                        } else {
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                    }
                    "/page2" => {
                        if cookie_str.contains("step=two")
                            && cookie_str.contains("sid=rotated_secret_2")
                        {
                            let html = "<!doctype html><html><head><title>Page 2</title></head>\
                                <body><main><h1>Second Page</h1>\
                                <p>Serialized crawl saw rotated cookie step=two.</p></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\n\
                                 Content-Type: text/html; charset=utf-8\r\n\
                                 Content-Length: {}\r\n\
                                 Connection: close\r\n\r\n{}",
                                html.len(),
                                html
                            )
                        } else {
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                    }
                    "/secret/fail?token=SENTINEL_QUERY_XYZ" => {
                        "HTTP/1.1 500 Internal Server Error\r\n\
                         Server: SENTINEL_SERVER_HDR\r\n\
                         Content-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                            .to_string()
                    }
                    "/asset.png" => {
                        if cookie_str.contains("sid=init_secret_1") {
                            let png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                png.len()
                            );
                            let _ = socket.write_all(hdr.as_bytes()).await;
                            let _ = socket.write_all(png).await;
                            return;
                        } else {
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                    }
                    "/set-ambient" => "HTTP/1.1 200 OK\r\n\
                         Set-Cookie: ambient=leak; Path=/\r\n\
                         Content-Type: text/plain\r\n\
                         Content-Length: 2\r\n\
                         Connection: close\r\n\r\nok"
                        .to_string(),
                    "/echo-cookie" => {
                        let body = cookie_val.as_deref().unwrap_or("NONE");
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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

    (port, log)
}

#[tokio::test]
async fn authenticated_runtime_touches_zero_state_dir_and_rotates_cookies_safely() {
    let (port, log) = spawn_auth_test_server().await;
    let state_dir = temp_dir("state");

    // Prepopulate site-cache.json with sentinel content AND make it unreadable
    // on Unix so any attempt to read/lock/write it would fail or leave a trace.
    let cache_path = state_dir.join("site-cache.json");
    let sentinel_cache = b"{\"localhost\":{\"strategy\":\"cef\"}}";
    std::fs::write(&cache_path, sentinel_cache).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cache_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    }

    let jar = localhost_jar(serde_json::json!([{
        "name": "sid",
        "value": "init_secret_1",
        "domain": "localhost",
        "path": "/",
        "expires": -1,
        "httpOnly": true,
        "secure": false,
        "sameSite": "Lax"
    }]));

    let cfg = RuntimeConfig {
        state_dir: state_dir.clone(),
        timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let ctx = RuntimeContext::new_authenticated(cfg, jar, None).unwrap();

    // 1. Authenticated fetch with robots=true: robots.txt runs on anonymous
    // cookieless client, redirect rotates sid -> rotated_secret_2, dashboard succeeds.
    let opts = FetchOptions {
        respect_robots: true,
        ..Default::default()
    };
    let out = fetch_document(&ctx, &format!("http://localhost:{port}/start"), &opts)
        .await
        .expect("authenticated redirect rotation fetch must succeed");
    assert!(out.content.contains("Authenticated Vault"));
    assert!(out.content.contains("rotated session"));

    // Verify robots.txt received ZERO Cookie header.
    {
        let entries = log.lock().unwrap();
        let robots_req = entries
            .iter()
            .find(|(p, _)| p == "/robots.txt")
            .expect("robots.txt should have been checked");
        assert_eq!(
            robots_req.1, None,
            "robots.txt must be anonymous/cookieless"
        );
    }

    // 2. Verify zero state_dir mutations (no data/, no artifacts/, no site-cache.lock).
    assert!(!state_dir.join("data").exists());
    assert!(!state_dir.join("artifacts").exists());
    assert!(!state_dir.join("site-cache.lock").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cache_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_eq!(std::fs::read(&cache_path).unwrap(), sentinel_cache);

    // 3. Authenticated serialized crawl: /dashboard rotates step=two -> /page2
    // receives BOTH rotated_secret_2 and step=two deterministically.
    let crawl_res = crawl(
        &ctx,
        &format!("http://localhost:{port}/dashboard"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 4,
            format: OutputFormat::Markdown,
            extract_mode: ExtractMode::Clean,
            respect_robots: true,
            path_filter: None,
        },
    )
    .await
    .expect("authenticated crawl should succeed");
    assert_eq!(crawl_res.pages.len(), 2);
    assert!(crawl_res
        .pages
        .iter()
        .any(|p| p.content.contains("step=two")));

    // 4. Sanitized authenticated diagnostics: path, query, headers, and cookie
    // values must NEVER appear in FetchError formatting.
    let err = fetch_raw(
        &ctx,
        &format!("http://localhost:{port}/secret/fail?token=SENTINEL_QUERY_XYZ"),
        false,
    )
    .await
    .unwrap_err();
    let err_str = err.to_string();
    assert!(err_str.contains(&format!("http://localhost:{port}")));
    assert!(!err_str.contains("SENTINEL_QUERY_XYZ"));
    assert!(!err_str.contains("SENTINEL_SERVER_HDR"));
    assert!(!err_str.contains("/secret/fail"));
    assert!(!err_str.contains("rotated_secret_2"));

    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn authenticated_staging_requires_explicit_output_dir_and_never_touches_state_artifacts() {
    let (port, _log) = spawn_auth_test_server().await;
    let state_dir = temp_dir("stage-state");
    let out_dir = temp_dir("stage-out");

    let mk_jar = || {
        localhost_jar(serde_json::json!([{
            "name": "sid",
            "value": "init_secret_1",
            "domain": "localhost",
            "path": "/",
            "expires": -1,
            "httpOnly": true,
            "secure": false,
            "sameSite": "Lax"
        }]))
    };

    // Without output_dir: fails loud and never creates state_dir/artifacts.
    let ctx_no_out = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        mk_jar(),
        None,
    )
    .unwrap();
    assert!(fetch_staged_asset(
        &ctx_no_out,
        &format!("http://localhost:{port}/asset.png"),
        None,
        false,
    )
    .await
    .is_err());
    assert!(!state_dir.join("artifacts").exists());

    // With explicit private output_dir: writes into output_dir at 0600, zero state_dir/artifacts.
    let ctx_out = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        mk_jar(),
        Some(out_dir.clone()),
    )
    .unwrap();
    let staged = fetch_staged_asset(
        &ctx_out,
        &format!("http://localhost:{port}/asset.png"),
        None,
        false,
    )
    .await
    .expect("authenticated staging into explicit --output-dir must succeed");
    assert!(staged.staged_path.starts_with(out_dir.to_str().unwrap()));
    assert!(!state_dir.join("artifacts").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(&staged.staged_path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn ephemeral_reqwest_and_http1_clients_never_replay_ambient_cookies() {
    let (port, _log) = spawn_auth_test_server().await;
    let opts = RequestHeaderOptions {
        disable_redirects: true,
        ..Default::default()
    };

    for client in [
        TransportClient::new_ephemeral_reqwest(None, Duration::from_secs(5), false).unwrap(),
        TransportClient::new_ephemeral_http1(None, Duration::from_secs(5)).unwrap(),
    ] {
        let r1 = client
            .get_ephemeral_hop(
                &format!("http://localhost:{port}/set-ambient"),
                Duration::from_secs(5),
                65536,
                &opts,
                None,
            )
            .await
            .unwrap();
        assert_eq!(r1.set_cookies.len(), 1);
        assert!(r1.set_cookies[0].starts_with("ambient=leak"));

        // Intentionally cookieless follow-up on the SAME client must send NONE.
        let r2 = client
            .get_ephemeral_hop(
                &format!("http://localhost:{port}/echo-cookie"),
                Duration::from_secs(5),
                65536,
                &opts,
                None,
            )
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&r2.body), "NONE");
    }
}
