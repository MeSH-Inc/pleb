//! Observable isolation tests for Milestone 9 (`AuthenticatedRuntime`,
//! ephemeral HTTP backends, `Set-Cookie` rotation, anonymous `robots.txt`,
//! zero `state_dir` touch, private staging, diagnostic redaction, and crawl).

use crate::common::{test_runtime_config, MockHttpResponse, MockHttpServer, PlebCmd, TempStateDir};
use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::RuntimeContext;
use pleb::crawl::{crawl, CrawlOptions};
use pleb::extract::{ExtractionScope, OutputFormat};
use pleb::fetch::{fetch_document, fetch_raw, fetch_staged_asset, FetchOptions};
use pleb::transport::{RequestHeaderOptions, TransportClient};
use std::path::Path;
use std::time::Duration;

fn localhost_jar(cookies: serde_json::Value) -> PinnedCookieJar {
    let payload = serde_json::json!({ "cookies": cookies });
    let pin = CookieDomainPin::parse("localhost").unwrap();
    PinnedCookieJar::from_json_bytes(&serde_json::to_vec(&payload).unwrap(), pin).unwrap()
}

fn cookie_json(name: &str, value: &str, same_site: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name, "value": value, "domain": "localhost", "path": "/",
        "expires": -1, "httpOnly": true, "secure": false, "sameSite": same_site
    })
}

fn sid_jar(value: &str) -> PinnedCookieJar {
    localhost_jar(serde_json::json!([cookie_json("sid", value, "Lax")]))
}

fn auth_ctx(state_dir: &Path, jar: PinnedCookieJar, out_dir: Option<&Path>) -> RuntimeContext {
    RuntimeContext::new_authenticated(
        test_runtime_config(state_dir),
        jar,
        out_dir.map(Path::to_path_buf),
    )
    .unwrap()
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().mode() & 0o777
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn spawn_auth_test_server() -> MockHttpServer {
    MockHttpServer::spawn(|req| {
        let cookie_str = req.header("cookie").unwrap_or("");
        match req.path.as_str() {
            // Sets a trap cookie to verify robots.txt never pollutes the auth jar.
            "/robots.txt" => MockHttpResponse::build(
                "200 OK",
                "text/plain",
                &[("Set-Cookie", "robots_trap=evil_1; Path=/")],
                b"User-agent: *\nAllow: /\n",
            ),
            "/start" if cookie_str.contains("sid=init_secret_1") => MockHttpResponse::build(
                "302 Found",
                "",
                &[
                    ("Location", "/dashboard"),
                    ("Set-Cookie", "sid=rotated_secret_2; Path=/; HttpOnly"),
                ],
                b"",
            ),
            "/start" => MockHttpResponse::build(
                "401 Unauthorized",
                "text/html",
                &[("WWW-Authenticate", "Bearer SENTINEL_AUTH_HEADER")],
                b"<html><body>Please sign in.</body></html>",
            ),
            "/dashboard"
                if cookie_str.contains("sid=rotated_secret_2")
                    && !cookie_str.contains("robots_trap") =>
            {
                MockHttpResponse::build(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Set-Cookie", "step=two; Path=/")],
                    b"<!doctype html><html><head><title>Vault</title></head><body><main><h1>Authenticated Vault</h1><p>Private quarterly ledger verified with rotated session.</p><a href=\"/page2\">Page Two</a></main></body></html>",
                )
            }
            "/dashboard" => MockHttpResponse::build("403 Forbidden", "", &[], b""),
            "/page2"
                if cookie_str.contains("step=two")
                    && cookie_str.contains("sid=rotated_secret_2") =>
            {
                MockHttpResponse::html("<!doctype html><html><head><title>Page 2</title></head><body><main><h1>Second Page</h1><p>Serialized crawl saw rotated cookie step=two.</p></main></body></html>")
            }
            "/page2" => MockHttpResponse::build("403 Forbidden", "", &[], b""),
            "/secret/fail?token=SENTINEL_QUERY_XYZ" => MockHttpResponse::build(
                "500 Internal Server Error",
                "",
                &[("Server", "SENTINEL_SERVER_HDR")],
                b"",
            ),
            "/asset.png" if cookie_str.contains("sid=init_secret_1") => {
                MockHttpResponse::ok("image/png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
            }
            "/asset.png" => MockHttpResponse::build("401 Unauthorized", "", &[], b""),
            "/set-ambient" => MockHttpResponse::build(
                "200 OK",
                "text/plain",
                &[("Set-Cookie", "ambient=leak; Path=/")],
                b"ok",
            ),
            "/echo-cookie" => {
                MockHttpResponse::text("200 OK", req.header("cookie").unwrap_or("NONE"))
            }
            _ => MockHttpResponse::build("404 Not Found", "", &[], b""),
        }
    })
    .await
}

#[tokio::test]
async fn authenticated_runtime_touches_zero_state_dir_and_rotates_cookies_safely() {
    let server = spawn_auth_test_server().await;
    let port = server.port();
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path();

    // Prepopulate site-cache.json with sentinel content AND make it unreadable
    // on Unix so any attempt to read/lock/write it would fail or leave a trace.
    let sentinel_cache = b"{\"localhost\":{\"strategy\":\"cef\"}}";
    let cache_path = state_dir_guard.write_file("site-cache.json", sentinel_cache);
    #[cfg(unix)]
    set_mode(&cache_path, 0o000);

    let ctx = auth_ctx(state_dir, sid_jar("init_secret_1"), None);

    // 1. Authenticated fetch with robots=true: robots.txt runs on anonymous
    // cookieless client, redirect rotates sid -> rotated_secret_2, dashboard succeeds.
    let out = fetch_document(
        &ctx,
        &format!("http://localhost:{port}/start"),
        &FetchOptions {
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .expect("authenticated redirect rotation fetch must succeed");
    assert!(out.content.contains("Authenticated Vault"));
    assert!(out.content.contains("rotated session"));

    // Verify robots.txt received ZERO Cookie header.
    let entries = server.recorded();
    let robots_req = entries
        .iter()
        .find(|r| r.path == "/robots.txt")
        .expect("robots.txt should have been checked");
    assert_eq!(
        robots_req.header("cookie"),
        None,
        "robots.txt must be anonymous/cookieless"
    );

    // 2. Verify zero state_dir mutations (no data/, no artifacts/, no site-cache.lock).
    assert!(!state_dir.join("data").exists());
    assert!(!state_dir.join("artifacts").exists());
    assert!(!state_dir.join("site-cache.lock").exists());
    #[cfg(unix)]
    set_mode(&cache_path, 0o600);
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
    let server = spawn_auth_test_server().await;
    let port = server.port();
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path();
    let out_dir_guard = TempStateDir::new();
    let out_dir = out_dir_guard.path();

    // Without output_dir: fails loud and never creates state_dir/artifacts.
    let ctx_no_out = auth_ctx(state_dir, sid_jar("init_secret_1"), None);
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
    let ctx_out = auth_ctx(state_dir, sid_jar("init_secret_1"), Some(out_dir));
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
    assert_eq!(file_mode(Path::new(&staged.staged_path)), 0o600);
}

#[tokio::test]
async fn ephemeral_http1_clients_never_replay_ambient_cookies() {
    let server = spawn_auth_test_server().await;
    let port = server.port();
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
    let server = spawn_auth_test_server().await;
    let port = server.port();
    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path();
    let out_dir_guard = TempStateDir::new();
    let out_dir = out_dir_guard.path();

    let valid_json = serde_json::json!({
        "cookies": [cookie_json("sid", "init_secret_1", "Lax")]
    })
    .to_string();
    #[cfg(unix)]
    let state_file = out_dir_guard.write_private_file("storage.json", &valid_json);
    #[cfg(not(unix))]
    let state_file = out_dir_guard.write_file("storage.json", &valid_json);
    let state_arg = state_file.to_str().unwrap();
    let base_cmd = || PlebCmd::new(state_dir).with_state_dir_flag();
    let start_url = format!("http://localhost:{port}/start");

    // 1. Missing --cookie-domain -> exit 6 (invalid_input).
    let out = base_cmd()
        .args(["--json", "fetch", "--storage-state", state_arg, &start_url])
        .output();
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid_input"));

    // 2. --render cef rejected upfront -> exit 6.
    let out = base_cmd()
        .args([
            "fetch",
            "--render",
            "cef",
            "--storage-state",
            state_arg,
            "--cookie-domain",
            "localhost",
            &start_url,
        ])
        .output();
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
        .output();
    assert_eq!(out.status.code(), Some(6));

    // 4. --stage without --output-dir rejected upfront -> exit 6.
    let out = base_cmd()
        .args([
            "fetch",
            "--stage",
            "--storage-state",
            state_arg,
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/asset.png"),
        ])
        .output();
    assert_eq!(out.status.code(), Some(6));

    // 5. Mixed out-of-pin batch rejected upfront at preflight -> exit 6, zero stdout.
    let out = base_cmd()
        .args([
            "fetch",
            "--jsonl",
            "--storage-state",
            state_arg,
            "--cookie-domain",
            "localhost",
            &start_url,
            "https://other.example.com/page",
        ])
        .output();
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
            state_arg,
            "--cookie-domain",
            "localhost",
            &start_url,
        ])
        .output();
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
    assert!(std::fs::read_to_string(&jsonl_file)
        .unwrap()
        .contains("Authenticated Vault"));
    #[cfg(unix)]
    assert_eq!(file_mode(&jsonl_file), 0o600);

    // 6. --storage-state - piped via stdin + private atomic -o file (0600).
    let out_file = out_dir.join("fetched.md");
    let res = base_cmd()
        .args([
            "--quiet",
            "fetch",
            "--storage-state",
            "-",
            "--cookie-domain",
            "localhost",
            "-o",
            out_file.to_str().unwrap(),
            &start_url,
        ])
        .stdin(valid_json.into_bytes())
        .output();
    assert!(
        res.status.success(),
        "stdin storageState fetch failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(std::fs::read_to_string(&out_file)
        .unwrap()
        .contains("Authenticated Vault"));
    #[cfg(unix)]
    assert_eq!(file_mode(&out_file), 0o600);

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
            state_arg,
            "--cookie-domain",
            "localhost",
            &format!("http://localhost:{port}/asset.png"),
        ])
        .output();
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
            state_arg,
            "--cookie-domain",
            "localhost",
            &start_url,
        ])
        .output();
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
    // Second-origin listener (different port on localhost) must receive ZERO requests.
    let second =
        MockHttpServer::spawn(|_| MockHttpResponse::build("200 OK", "", &[], b"leak")).await;
    let second_port = second.port();
    let primary = MockHttpServer::spawn(move |_| {
        MockHttpResponse::redirect(
            "302 Found",
            &format!("http://localhost:{second_port}/steal"),
        )
    })
    .await;

    let state_dir_guard = TempStateDir::new();
    let ctx = auth_ctx(state_dir_guard.path(), sid_jar("CROSS_ORIGIN_SECRET"), None);

    let err = fetch_document(
        &ctx,
        &format!("http://localhost:{}/start", primary.port()),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("redirect_blocked"),
        "expected redirect_blocked error, got: {err}"
    );
    assert_eq!(
        second.hit_count(),
        0,
        "second-origin listener must receive ZERO requests on cross-origin redirect"
    );
}

#[tokio::test]
async fn authenticated_stage_referer_enforces_samesite_and_coexists_with_daemon() {
    let server = MockHttpServer::spawn(|_| {
        MockHttpResponse::html("<html><head><title>Daemon Coexist</title></head><body><main><h1>OK</h1><p>Verified authenticated response.</p></main></body></html>")
    })
    .await;
    let port = server.port();

    let state_dir_guard = TempStateDir::new();
    let state_dir = state_dir_guard.path().to_path_buf();
    let out_dir_guard = TempStateDir::new();
    let state_json = serde_json::json!({
        "cookies": [
            cookie_json("strict_c", "S1", "Strict"),
            cookie_json("lax_c", "L1", "Lax")
        ],
        "origins": []
    })
    .to_string();
    #[cfg(unix)]
    let state_file = state_dir_guard.write_private_file("state.json", &state_json);
    #[cfg(not(unix))]
    let state_file = state_dir_guard.write_file("state.json", &state_json);

    // 1. Cross-site --referer on --stage must withhold SameSite=Strict and SameSite=Lax cookies.
    let jar = PinnedCookieJar::from_path(&state_file, CookieDomainPin::parse("localhost").unwrap())
        .unwrap();
    let ctx = auth_ctx(&state_dir, jar, Some(out_dir_guard.path()));
    fetch_staged_asset(
        &ctx,
        &format!("http://localhost:{port}/asset.html"),
        Some("https://other.example.org/page"),
        false,
    )
    .await
    .expect("cross-site referer stage fetch should succeed without leaking cookies");
    {
        let reqs = server.recorded();
        assert_eq!(reqs.len(), 1);
        let cookie = reqs[0].header("cookie").unwrap_or_default();
        assert!(
            cookie.is_empty(),
            "cross-site referer must withhold Strict/Lax cookies on subresource --stage, saw: {cookie:?}"
        );
    }

    // 2. Same-site --referer sends Strict and Lax cookies.
    fetch_staged_asset(
        &ctx,
        &format!("http://localhost:{port}/asset2.html"),
        Some(&format!("http://localhost:{port}/parent")),
        false,
    )
    .await
    .unwrap();
    {
        let reqs = server.recorded();
        assert_eq!(reqs.len(), 2);
        let cookie = reqs[1].header("cookie").unwrap_or_default();
        assert!(cookie.contains("strict_c=S1"));
        assert!(cookie.contains("lax_c=L1"));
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

        let auth_fetch = PlebCmd::new(&state_dir)
            .with_state_dir_flag()
            .args([
                "fetch",
                "--storage-state",
                state_file.to_str().unwrap(),
                "--cookie-domain",
                "localhost",
                &format!("http://localhost:{port}/coexist"),
            ])
            .output_async()
            .await;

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
            { "name": "host_only", "value": "v1", "domain": "app.example.com", "path": "/app", "secure": false, "httpOnly": true, "sameSite": "Lax" },
            { "name": "sub_domain", "value": "v2", "domain": ".example.com", "path": "/", "secure": true, "httpOnly": false, "sameSite": "Strict" }
        ]
    });
    let pin = CookieDomainPin::parse("example.com").unwrap();
    let mut jar =
        PinnedCookieJar::from_json_bytes(&serde_json::to_vec(&payload).unwrap(), pin).unwrap();
    let now = 1_700_000_000.0;
    let origin = |u| CanonicalOrigin::from_url(&url::Url::parse(u).unwrap()).unwrap();
    let app_https = origin("https://APP.EXAMPLE.COM/app/v1");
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
    let app_http = origin("http://app.example.com/app");
    assert!(jar
        .cookie_header_for(&app_http, "/app", same_site, now)
        .unwrap()
        .is_none());

    // Different subdomain gets .example.com cookie but NOT host-only app.example.com cookie.
    let other_sub = origin("https://api.example.com/app");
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
    let abort_srv = MockHttpServer::spawn(|_| {
        MockHttpResponse::raw(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\npartial")
    })
    .await;

    let dir = TempStateDir::new();
    let state_dir = dir.join("untouched-state");
    let ctx = auth_ctx(&state_dir, sid_jar("ephemeral-secret"), None);
    let _err = fetch_document(
        &ctx,
        &format!("http://localhost:{}/aborted", abort_srv.port()),
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        !state_dir.exists(),
        "interrupted authenticated fetch must leave zero state_dir files or directories"
    );
}

#[tokio::test]
async fn wave2_cli_cookie_header_stdin_fetch_crawl_scrubbing_and_refusals() {
    let server = MockHttpServer::spawn(|req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/index" => MockHttpResponse::html("<!doctype html><html><head><title>Auth Index</title></head><body><main><h1>Auth Index</h1><p>Welcome <a href=\"/page2\">next page</a>.</p></main></body></html>"),
        _ => MockHttpResponse::html("<!doctype html><html><head><title>Page Two</title></head><body><main><h1>Page Two</h1><p>Protected inner content verified.</p></main></body></html>"),
    })
    .await;
    let port = server.port();

    let root = TempStateDir::new();
    let unused_state = root.join("ephemeral-state");
    let run_piped = |args: &[&str], stdin_payload: &str| {
        PlebCmd::new(&unused_state)
            .with_state_dir_flag()
            .args(args.iter().copied())
            .stdin(stdin_payload.as_bytes().to_vec())
            .output_async()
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
    let log = server.recorded();
    assert!(
        log.iter()
            .any(|r| r.path == "/robots.txt" && r.header("cookie").is_none()),
        "robots.txt must be fetched cookieless: {log:?}"
    );
    assert!(
        log.iter().any(|r| r.path == "/page2"
            && r.header("cookie") == Some(format!("session={secret}; theme=dark").as_str())),
        "crawled page must receive piped cookies: {log:?}"
    );

    // 3. All required refusals (exit 6).
    let dummy_storage = root.write_file("dummy.json", b"{}");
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
}
