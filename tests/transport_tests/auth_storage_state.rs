//! Observable isolation tests for Milestone 9 (`AuthenticatedRuntime`,
//! ephemeral HTTP backends, `Set-Cookie` rotation, anonymous `robots.txt`,
//! zero `state_dir` touch, private staging, diagnostic redaction, and crawl).

use crate::common::{self, TempStateDir};
use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::crawl::{crawl, CrawlOptions};
use pleb::extract::{ExtractionScope, OutputFormat};
use pleb::fetch::{fetch_document, fetch_raw, fetch_staged_asset, FetchOptions};
use pleb::transport::{RequestHeaderOptions, TransportClient};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
                        let body = "User-agent: *\nAllow: /\n";
                        format!(
                            "HTTP/1.1 200 OK\r\n\
                             Set-Cookie: robots_trap=evil_1; Path=/\r\n\
                             Content-Type: text/plain\r\n\
                             Content-Length: {}\r\n\
                             Connection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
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
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();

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
            scope: ExtractionScope::Clean,
            respect_robots: true,
            path_filter: None,
            ..Default::default()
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
}

#[tokio::test]
async fn authenticated_staging_requires_explicit_output_dir_and_never_touches_state_artifacts() {
    let (port, _log) = spawn_auth_test_server().await;
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();
    let out_dir_guard = TempStateDir::new();
    let out_dir = out_dir_guard.path().to_path_buf();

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
}

#[tokio::test]
async fn ephemeral_http1_clients_never_replay_ambient_cookies() {
    let (port, _log) = spawn_auth_test_server().await;
    let opts = RequestHeaderOptions {
        disable_redirects: true,
        ..Default::default()
    };

    for client in [
        TransportClient::new_ephemeral_direct(None, Duration::from_secs(5)).unwrap(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_storage_state_preflight_stdin_pipe_private_output_and_crawl() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let (port, _log) = spawn_auth_test_server().await;
    let bin = env!("CARGO_BIN_EXE_pleb");
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();
    let out_dir_guard = TempStateDir::new();
    let out_dir = out_dir_guard.path().to_path_buf();

    let valid_json = serde_json::json!({
        "cookies": [{
            "name": "sid",
            "value": "init_secret_1",
            "domain": "localhost",
            "path": "/",
            "expires": -1,
            "httpOnly": true,
            "secure": false,
            "sameSite": "Lax"
        }]
    })
    .to_string();
    let state_file = out_dir.join("storage.json");
    std::fs::write(&state_file, &valid_json).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let base_cmd = || {
        let mut cmd = Command::new(bin);
        cmd.env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .arg("--state-dir")
            .arg(&state_dir);
        cmd
    };

    // 1. Missing --cookie-domain -> exit 1 (invalid_input).
    let out = base_cmd()
        .args([
            "--json",
            "fetch",
            "--storage-state",
            state_file.to_str().unwrap(),
            &format!("http://localhost:{port}/start"),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid_input"));

    // 2. --render cef rejected upfront -> exit 6.
    let out = base_cmd()
        .args([
            "fetch",
            "--render",
            "cef",
            "--storage-state",
            state_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/start"),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));

    // 3. --storage-state - + stdin URLs ('-') rejected -> exit 6.
    let out = base_cmd()
        .args([
            "fetch",
            "--storage-state",
            "-",
            "--cookie-domain",
            "localhost",
            "-",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));

    // 4. --stage without --output-dir rejected upfront -> exit 6.
    let out = base_cmd()
        .args([
            "fetch",
            "--stage",
            "--storage-state",
            state_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/asset.png"),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));

    // 5. Mixed out-of-pin batch rejected upfront at preflight -> exit 6, zero stdout.
    let out = base_cmd()
        .args([
            "fetch",
            "--jsonl",
            "--storage-state",
            state_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/start"),
            "https://other.example.com/page",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("outside --cookie-domain"));

    // 5b. Single-URL --jsonl -o <path> writes private 0600 file and leaves stdout empty,
    // and RUST_LOG=trace + -v never leaks cookie values into stderr.
    let jsonl_file = out_dir.join("single.jsonl");
    let out_jsonl = base_cmd()
        .env("RUST_LOG", "trace,tungstenite=trace")
        .args([
            "-v",
            "fetch",
            "--jsonl",
            "-o",
            jsonl_file.to_str().unwrap(),
            "--storage-state",
            state_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/start"),
        ])
        .output()
        .unwrap();
    assert!(
        out_jsonl.status.success(),
        "single-URL --jsonl -o failed: {}",
        String::from_utf8_lossy(&out_jsonl.stderr)
    );
    assert!(
        out_jsonl.stdout.is_empty(),
        "expected empty stdout with --jsonl -o, got: {}",
        String::from_utf8_lossy(&out_jsonl.stdout)
    );
    let stderr_str = String::from_utf8_lossy(&out_jsonl.stderr);
    assert!(!stderr_str.contains("init_secret_1"));
    assert!(!stderr_str.contains("rotated_secret_2"));
    let jsonl_body = std::fs::read_to_string(&jsonl_file).unwrap();
    assert!(jsonl_body.contains("Authenticated Vault"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(&jsonl_file).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 6. --storage-state - piped via stdin + private atomic -o file (0600).
    let out_file = out_dir.join("fetched.md");
    let mut child = base_cmd()
        .args([
            "--quiet",
            "fetch",
            "--storage-state",
            "-",
            "--cookie-domain",
            "localhost",
            "-o",
            out_file.to_str().unwrap(),
            &format!("http://localhost:{port}/start"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(valid_json.as_bytes())
        .unwrap();
    let res = child.wait_with_output().unwrap();
    assert!(
        res.status.success(),
        "stdin storageState fetch failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let saved = std::fs::read_to_string(&out_file).unwrap();
    assert!(saved.contains("Authenticated Vault"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(&out_file).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 7. Authenticated --stage with explicit private --output-dir succeeds and
    // leaves state_dir completely untouched.
    let stage_out = out_dir.join("staged-dir");
    let res = base_cmd()
        .args([
            "--quiet",
            "fetch",
            "--stage",
            "--output-dir",
            stage_out.to_str().unwrap(),
            "--storage-state",
            state_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/asset.png"),
        ])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "authenticated --stage failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let staged_path = String::from_utf8_lossy(&res.stdout).trim().to_string();
    assert!(staged_path.starts_with(stage_out.to_str().unwrap()));
    assert!(!state_dir.join("data").exists());
    assert!(!state_dir.join("artifacts").exists());

    // 8. Authenticated `pleb crawl` CLI end-to-end with cookie rotation.
    let res = base_cmd()
        .args([
            "--json",
            "crawl",
            "--depth",
            "1",
            "--max-pages",
            "4",
            "--storage-state",
            state_file.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/start"),
        ])
        .output()
        .unwrap();
    // /start redirects to /dashboard (same origin http://localhost:port), then crawls /page2!
    assert!(
        res.status.success(),
        "authenticated crawl failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let crawl_json: serde_json::Value = serde_json::from_slice(&res.stdout).unwrap();
    assert_eq!(crawl_json["pages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn authenticated_http_redirect_blocks_second_origin_with_zero_requests_received() {
    use std::sync::atomic::AtomicUsize;

    // Second-origin listener (different port on localhost) must receive ZERO requests.
    let second_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second_port = second_listener.local_addr().unwrap().port();
    let second_hits = Arc::new(AtomicUsize::new(0));
    let second_hits_bg = Arc::clone(&second_hits);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = second_listener.accept().await {
            second_hits_bg.fetch_add(1, Ordering::SeqCst);
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nleak")
                .await;
        }
    });

    // Primary-origin listener redirects to second_port.
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = primary_listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://localhost:{second_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();
    let jar = localhost_jar(serde_json::json!([{
        "name": "sid",
        "value": "CROSS_ORIGIN_SECRET",
        "domain": "localhost",
        "path": "/",
        "expires": -1,
        "httpOnly": true,
        "secure": false,
        "sameSite": "Lax"
    }]));
    let ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();

    let err = fetch_document(
        &ctx,
        &format!("http://localhost:{primary_port}/start"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("redirect_blocked"),
        "expected redirect_blocked error, got: {err}"
    );
    assert_eq!(
        second_hits.load(Ordering::SeqCst),
        0,
        "second-origin listener must receive ZERO requests on cross-origin redirect"
    );
}

#[tokio::test]
async fn authenticated_stage_referer_enforces_samesite_and_coexists_with_daemon() {
    let seen_cookies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen_cookies);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let cookie_val = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("cookie")
                        .then(|| v.trim().to_string())
                })
                .unwrap_or_default();
            seen_bg.lock().unwrap().push(cookie_val);
            let body = "<html><head><title>Daemon Coexist</title></head><body><main><h1>OK</h1><p>Verified authenticated response.</p></main></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();
    let out_dir_guard = TempStateDir::new();
    let out_dir = out_dir_guard.path().to_path_buf();
    let state_file = state_dir.join("state.json");
    let state_json = serde_json::json!({
        "cookies": [
            {
                "name": "strict_c",
                "value": "S1",
                "domain": "localhost",
                "path": "/",
                "expires": -1,
                "httpOnly": true,
                "secure": false,
                "sameSite": "Strict"
            },
            {
                "name": "lax_c",
                "value": "L1",
                "domain": "localhost",
                "path": "/",
                "expires": -1,
                "httpOnly": true,
                "secure": false,
                "sameSite": "Lax"
            }
        ],
        "origins": []
    });
    std::fs::write(&state_file, state_json.to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // 1. Cross-site --referer on --stage must withhold SameSite=Strict and SameSite=Lax cookies.
    let jar = PinnedCookieJar::from_path(&state_file, CookieDomainPin::parse("localhost").unwrap())
        .unwrap();
    let ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        jar,
        Some(out_dir.clone()),
    )
    .unwrap();
    let _staged = fetch_staged_asset(
        &ctx,
        &format!("http://localhost:{port}/asset.html"),
        Some("https://other.example.org/page"),
        false,
    )
    .await
    .expect("cross-site referer stage fetch should succeed without leaking cookies");
    {
        let cookies = seen_cookies.lock().unwrap();
        assert_eq!(cookies.len(), 1);
        assert!(
            cookies[0].is_empty(),
            "cross-site referer must withhold Strict/Lax cookies on subresource --stage, saw: {:?}",
            cookies[0]
        );
    }

    // 2. Same-site --referer sends Strict and Lax cookies.
    let _staged_same = fetch_staged_asset(
        &ctx,
        &format!("http://localhost:{port}/asset2.html"),
        Some(&format!("http://localhost:{port}/parent")),
        false,
    )
    .await
    .unwrap();
    {
        let cookies = seen_cookies.lock().unwrap();
        assert_eq!(cookies.len(), 2);
        assert!(cookies[1].contains("strict_c=S1"));
        assert!(cookies[1].contains("lax_c=L1"));
    }

    // 3. Authenticated CLI fetch coexists with a live pleb daemon on the same --state-dir
    // and never routes through the daemon or touches daemon site cache.
    #[cfg(unix)]
    {
        let daemon_dir = state_dir.clone();
        let daemon_handle = tokio::spawn(async move {
            pleb::daemon::run_daemon(daemon_dir, Duration::from_secs(30), false).await
        });

        let mut before = None;
        for _ in 0..80 {
            if let Some(status) = pleb::daemon::daemon_ping(&state_dir).await {
                before = Some(status);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let before = before.expect("daemon failed to start and answer ping");
        assert_eq!(before.cronet_slots, 0);

        // An ordinary network answer would drop this hint.
        let site_cache = state_dir.join("site-cache.json");
        let url = url::Url::parse(&format!("http://localhost:{port}/coexist")).unwrap();
        pleb::policy::SiteCache::load(site_cache.clone())
            .record(&pleb::policy::SiteCache::key(&url), "cef");
        let hints_before = std::fs::read(&site_cache).unwrap();

        let bin = env!("CARGO_BIN_EXE_pleb");
        let auth_fetch = tokio::process::Command::new(bin)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .args([
                "--state-dir",
                state_dir.to_str().unwrap(),
                "fetch",
                "--storage-state",
                state_file.to_str().unwrap(),
                "--cookie-domain",
                "localhost",
                &format!("http://localhost:{port}/coexist"),
            ])
            .output()
            .await
            .unwrap();

        let after = pleb::daemon::daemon_ping(&state_dir)
            .await
            .expect("daemon should still be alive after authenticated fetch");
        assert_eq!(
            after.cronet_slots, 0,
            "authenticated fetch must never initialize or route through the shared daemon"
        );
        let _ = pleb::daemon::daemon_stop(&state_dir).await;
        let _ = daemon_handle.await;

        assert!(
            auth_fetch.status.success(),
            "authenticated fetch failed while daemon was running: {}",
            String::from_utf8_lossy(&auth_fetch.stderr)
        );
        assert!(
            String::from_utf8_lossy(&auth_fetch.stdout)
                .contains("Verified authenticated response."),
            "expected authenticated body"
        );
        assert_eq!(
            std::fs::read(&site_cache).unwrap(),
            hints_before,
            "authenticated fetch must never write site-cache.json"
        );
    }
}

#[tokio::test]
async fn differential_rfc6265bis_cookie_fidelity_and_zero_state_bleed_on_interrupted_run() {
    use pleb::auth::storage_state::{CanonicalOrigin, CookieRequestContext};

    // 1. Differential RFC 6265bis cookie matching: host-only vs domain, case-insensitive host,
    //    path-prefix segment boundaries (/app vs /application), HTTPS downgrade refusal,
    //    SameSite=Strict vs Lax across top-level vs subresource cross-site hops, and Set-Cookie Max-Age=0 deletion.
    let payload = serde_json::json!({
        "cookies": [
            {
                "name": "host_only",
                "value": "v1",
                "domain": "app.example.com",
                "path": "/app",
                "secure": false,
                "httpOnly": true,
                "sameSite": "Lax"
            },
            {
                "name": "sub_domain",
                "value": "v2",
                "domain": ".example.com",
                "path": "/",
                "secure": true,
                "httpOnly": false,
                "sameSite": "Strict"
            }
        ]
    });
    let pin = CookieDomainPin::parse("example.com").unwrap();
    let mut jar =
        PinnedCookieJar::from_json_bytes(&serde_json::to_vec(&payload).unwrap(), pin).unwrap();
    let now = 1_700_000_000.0;

    let app_https =
        CanonicalOrigin::from_url(&url::Url::parse("https://APP.EXAMPLE.COM/app/v1").unwrap())
            .unwrap();
    let same_site = CookieRequestContext::top_level(None, false);
    let cross_top = CookieRequestContext::top_level(None, true);
    let cross_sub = CookieRequestContext::subresource(None, true);

    // Path prefix /app matches /app and /app/v1, NOT /application.
    let app_hdr = jar
        .cookie_header_for(&app_https, "/app/v1", same_site, now)
        .unwrap()
        .unwrap();
    assert!(app_hdr.as_str().contains("host_only=v1"), "{:?}", app_hdr);
    assert!(app_hdr.as_str().contains("sub_domain=v2"), "{:?}", app_hdr);

    // Sibling path /application must NOT receive path=/app cookie.
    let sib_hdr = jar
        .cookie_header_for(&app_https, "/application", same_site, now)
        .unwrap()
        .unwrap();
    assert!(!sib_hdr.as_str().contains("host_only=v1"));
    assert!(sib_hdr.as_str().contains("sub_domain=v2"));

    // Plaintext http:// to a non-localhost pin refuses ALL cookies (HTTPS downgrade guard).
    let app_http =
        CanonicalOrigin::from_url(&url::Url::parse("http://app.example.com/app").unwrap()).unwrap();
    assert!(jar
        .cookie_header_for(&app_http, "/app", same_site, now)
        .unwrap()
        .is_none());

    // Different subdomain gets .example.com cookie but NOT host-only app.example.com cookie.
    let other_sub =
        CanonicalOrigin::from_url(&url::Url::parse("https://api.example.com/app").unwrap())
            .unwrap();
    let other_hdr = jar
        .cookie_header_for(&other_sub, "/app", same_site, now)
        .unwrap()
        .unwrap();
    assert!(!other_hdr.as_str().contains("host_only=v1"));
    assert!(other_hdr.as_str().contains("sub_domain=v2"));

    // Cross-site top-level navigation strips SameSite=Strict while retaining SameSite=Lax.
    let cross_top_hdr = jar
        .cookie_header_for(&app_https, "/app", cross_top, now)
        .unwrap()
        .unwrap();
    assert!(cross_top_hdr.as_str().contains("host_only=v1"));
    assert!(!cross_top_hdr.as_str().contains("sub_domain=v2"));

    // Cross-site subresource request strips BOTH SameSite=Strict and SameSite=Lax.
    assert!(jar
        .cookie_header_for(&app_https, "/app", cross_sub, now)
        .unwrap()
        .is_none());

    // Set-Cookie Max-Age=0 deletes host_only cleanly.
    jar.apply_set_cookie_headers(
        &app_https,
        "/app/v1",
        &["host_only=; Path=/app; Max-Age=0"],
        now,
    );
    let after_del = jar
        .cookie_header_for(&app_https, "/app/v1", same_site, now)
        .unwrap()
        .unwrap();
    assert!(!after_del.as_str().contains("host_only="));
    assert!(after_del.as_str().contains("sub_domain=v2"));

    // 2. Interrupted/errored authenticated fetch leaves ZERO state artifacts in state_dir.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let abort_srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            // Drop socket abruptly mid-response to simulate interrupted session.
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\npartial")
                .await;
        }
    });

    let dir = TempStateDir::new();
    let state_dir = dir.path().join("untouched-state");
    let jar = localhost_jar(serde_json::json!([{
        "name": "sid",
        "value": "ephemeral-secret",
        "domain": "localhost",
        "path": "/",
        "secure": false,
        "httpOnly": true,
        "sameSite": "Lax"
    }]));
    let ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state_dir.clone(),
            use_daemon: false,
            timeout: Duration::from_secs(5),
            ..RuntimeConfig::default()
        },
        jar,
        None,
    )
    .unwrap();
    let err = fetch_document(
        &ctx,
        &format!("http://localhost:{port}/aborted"),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    let _ = err;
    abort_srv.abort();

    assert!(
        !state_dir.exists(),
        "interrupted authenticated fetch must leave zero state_dir files or directories"
    );
}

#[tokio::test]
async fn wave2_cli_cookie_header_stdin_fetch_crawl_scrubbing_and_refusals() {
    use std::process::Stdio;
    use std::sync::Mutex;

    type CookieLog = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let seen_cookies: CookieLog = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_cookies);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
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
                let cookie = req.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("cookie")
                        .then(|| v.trim().to_string())
                });
                seen.lock().unwrap().push((path.clone(), cookie));
                let resp = match path.as_str() {
                    "/robots.txt" => {
                        let body = "User-agent: *\nAllow: /\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/index" => {
                        let body = "<!doctype html><html><head><title>Auth Index</title></head><body><main><h1>Auth Index</h1><p>Welcome <a href=\"/page2\">next page</a>.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => {
                        let body = "<!doctype html><html><head><title>Page Two</title></head><body><main><h1>Page Two</h1><p>Protected inner content verified.</p></main></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let bin = env!("CARGO_BIN_EXE_pleb");
    let root = TempStateDir::new();
    let unused_state = root.path().join("ephemeral-state");
    let run_piped = |args: &[&str], stdin_payload: &str| {
        let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let payload = stdin_payload.as_bytes().to_vec();
        let state_path = unused_state.clone();
        async move {
            let mut cmd = tokio::process::Command::new(bin);
            cmd.env("PLEB_NO_HOME_CEF", "1")
                .env("PLEB_NO_KEYCHAIN", "1")
                .env_remove("PLEB_CDP_URL");
            common::scrub_proxy_env_tokio(&mut cmd);
            cmd.arg("--state-dir")
                .arg(&state_path)
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn pleb");
            {
                let mut stdin = child.stdin.take().unwrap();
                stdin.write_all(&payload).await.unwrap();
                stdin.shutdown().await.unwrap();
            }
            child.wait_with_output().await.unwrap()
        }
    };

    let index_url = format!("http://localhost:{port}/index");
    let secret = "EPHEMERAL_COOKIE_SECRET_991";

    // 1. `pleb fetch --verbose --cookie-header - --cookie-domain localhost <url>`:
    //    delivers cookies on pin, writes ZERO disk state, scrubs secret from `--verbose` logs.
    let fetch_out = run_piped(
        &[
            "--verbose",
            "fetch",
            "--no-daemon",
            "--render",
            "cronet",
            "--cookie-header",
            "-",
            "--cookie-domain",
            "localhost",
            &index_url,
        ],
        &format!("Cookie: session={secret}; theme=dark\n"),
    )
    .await;
    assert_eq!(
        fetch_out.status.code(),
        Some(0),
        "fetch --cookie-header - failed: {}",
        String::from_utf8_lossy(&fetch_out.stderr)
    );
    assert!(String::from_utf8_lossy(&fetch_out.stdout).contains("Auth Index"));
    assert!(
        !String::from_utf8_lossy(&fetch_out.stderr).contains(secret),
        "verbose stderr leaked cookie secret"
    );
    assert!(
        !unused_state.exists(),
        "ephemeral --cookie-header - fetch must write zero state_dir files"
    );

    // 2. `pleb crawl --cookie-header - --cookie-domain localhost <url>`:
    //    fetches `/robots.txt` cookieless, sends cookies on crawled pages, writes ZERO disk state.
    let crawl_out = run_piped(
        &[
            "--json",
            "crawl",
            "--max-pages",
            "2",
            "--depth",
            "1",
            "--cookie-header",
            "-",
            "--cookie-domain",
            "localhost",
            &index_url,
        ],
        &format!("Cookie: session={secret}; theme=dark\n"),
    )
    .await;
    assert_eq!(
        crawl_out.status.code(),
        Some(0),
        "crawl --cookie-header - failed: {}",
        String::from_utf8_lossy(&crawl_out.stderr)
    );
    let crawl_json: serde_json::Value = serde_json::from_slice(&crawl_out.stdout).unwrap();
    assert_eq!(crawl_json["pages"].as_array().unwrap().len(), 2);
    assert!(
        !unused_state.exists(),
        "ephemeral --cookie-header - crawl must write zero state_dir files"
    );
    {
        let log = seen_cookies.lock().unwrap();
        assert!(
            log.iter().any(|(p, c)| p == "/robots.txt" && c.is_none()),
            "robots.txt must be fetched cookieless: {log:?}"
        );
        assert!(
            log.iter().any(|(p, c)| p == "/page2"
                && c.as_deref() == Some(&format!("session={secret}; theme=dark"))),
            "crawled page must receive piped cookies: {log:?}"
        );
    }

    // 3. All required refusals (exit 6):
    //    - non-`-` value (`--cookie-header file.txt`)
    //    - `fetch -` batch stdin collision
    //    - `--no-navigate` conflict
    //    - `--storage-state` conflict
    //    - `__Host-` / `__Secure-` prefix on localhost HTTP pin
    //    - missing `--cookie-domain`
    let dummy_storage = root.path().join("dummy.json");
    std::fs::write(&dummy_storage, b"{}").unwrap();
    let refusal_cases: &[(&[&str], &str)] = &[
        (
            &[
                "--json",
                "fetch",
                "--cookie-header",
                "file.txt",
                "--cookie-domain",
                "localhost",
                &index_url,
            ],
            "session=abc\n",
        ),
        (
            &[
                "--json",
                "fetch",
                "--cookie-header",
                "-",
                "--cookie-domain",
                "localhost",
                "-",
            ],
            "session=abc\n",
        ),
        (
            &[
                "--json",
                "fetch",
                "--no-navigate",
                "--render",
                "cdp",
                "--cookie-header",
                "-",
                "--cookie-domain",
                "localhost",
                &index_url,
            ],
            "session=abc\n",
        ),
        (
            &[
                "--json",
                "fetch",
                "--storage-state",
                dummy_storage.to_str().unwrap(),
                "--cookie-header",
                "-",
                "--cookie-domain",
                "localhost",
                &index_url,
            ],
            "session=abc\n",
        ),
        (
            &[
                "--json",
                "fetch",
                "--cookie-header",
                "-",
                "--cookie-domain",
                "localhost",
                &index_url,
            ],
            "__Host-sid=abc\n",
        ),
        (
            &[
                "--json",
                "fetch",
                "--cookie-header",
                "-",
                "--cookie-domain",
                "localhost",
                &index_url,
            ],
            "__Secure-sid=abc\n",
        ),
        (
            &["--json", "fetch", "--cookie-header", "-", &index_url],
            "session=abc\n",
        ),
    ];
    for (args, payload) in refusal_cases {
        let out = run_piped(args, payload).await;
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {args:?} with {payload:?}, got {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    server.abort();
}
