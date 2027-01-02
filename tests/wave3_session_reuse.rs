mod common;

use common::{http_response, MockHttpServer, TempStateDir};
use pleb::arguments::Sha256Digest;
use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
use pleb::context::{AuthenticatedContext, RuntimeConfig, RuntimeContext};
use pleb::extract::{ExtractOptions, FindTerms};
use pleb::fetch::{fetch_document, FetchError, FetchOptions, FetchOutput};
use pleb::policy::RenderMode;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn count_page_cache_files(dir: &Path) -> usize {
    let pc = dir.join("page-cache");
    let Ok(rd) = std::fs::read_dir(&pc) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .count()
}

#[tokio::test]
async fn c1_in_process_session_digest_buffer_replays_pinned_reads_without_daemon_or_disk() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let doc_hits = Arc::new(AtomicUsize::new(0));
    let nostore_hits = Arc::new(AtomicUsize::new(0));
    let lru_hits = Arc::new(AtomicUsize::new(0));
    let server = MockHttpServer::spawn({
        let doc_hits = Arc::clone(&doc_hits);
        let nostore_hits = Arc::clone(&nostore_hits);
        let lru_hits = Arc::clone(&lru_hits);
        move |req| {
            let route = req.route().to_string();
            if route == "/datasheet" {
                doc_hits.fetch_add(1, Ordering::SeqCst);
                return http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[
                        ("Cache-Control", "private, no-cache"),
                        ("Vary", "Cookie"),
                        ("Set-Cookie", "sid=ephemeral; Path=/"),
                    ],
                    b"<html><head><title>RP2350 Spec</title></head><body><main><h1>RP2350 Spec</h1><h2>Electrical</h2><p>VDD range 1.8V to 3.3V.</p><h2>Memory</h2><p>520 KB on-chip SRAM across 10 banks.</p></main></body></html>",
                );
            }
            if route == "/nostore" {
                nostore_hits.fetch_add(1, Ordering::SeqCst);
                return http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "private, no-store")],
                    b"<html><head><title>No Store</title></head><body><main><h1>No Store</h1><p>Secret ephemeral content.</p></main></body></html>",
                );
            }
            if let Some(idx) = route.strip_prefix("/lru/") {
                lru_hits.fetch_add(1, Ordering::SeqCst);
                let body = format!(
                    "<html><head><title>Doc {idx}</title></head><body><main><h1>Doc {idx}</h1><p>Payload for item {idx}.</p></main></body></html>"
                );
                return http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "private, no-cache")],
                    body.as_bytes(),
                );
            }
            http_response("404 Not Found", "text/plain", &[], b"not found")
        }
    })
    .await;
    let addr = server.addr();

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        cef_renderer_executable: Some(state.path().join("missing-cef")),
        ..Default::default()
    })
    .unwrap();

    let doc_url = format!("http://localhost:{}/datasheet", addr.port());
    let nostore_url = format!("http://localhost:{}/nostore", addr.port());

    // 1. Initial outline fetch hits origin once; page-cache refuses private/Set-Cookie/Vary:Cookie.
    let outline_opts = FetchOptions {
        extract: ExtractOptions {
            outline: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let first = fetch_document(&ctx, &doc_url, &outline_opts).await.unwrap();
    assert_eq!(doc_hits.load(Ordering::SeqCst), 1);
    assert!(!first.cached);
    assert_eq!(count_page_cache_files(state.path()), 0);
    let digest: Sha256Digest = first.acquired_sha256.parse().unwrap();

    // 2. Four pinned follow-ups (find, sections, offset, outline) reuse in-process RAM with 0 origin hits.
    let find_out = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some(digest.clone()),
            extract: ExtractOptions {
                find: FindTerms::new(["520 KB".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(find_out.cached);
    assert!(find_out.content.contains("520 KB on-chip SRAM"));

    let sec_out = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some(digest.clone()),
            extract: ExtractOptions {
                sections: vec!["#3".into()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(sec_out.cached);
    assert!(sec_out.content.contains("520 KB on-chip SRAM"));

    let offset_out = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some(digest.clone()),
            extract: ExtractOptions {
                offset: 10,
                max_bytes: Some(120),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(offset_out.cached);

    let re_outline = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some(digest.clone()),
            ..outline_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(re_outline.cached);
    assert_eq!(
        doc_hits.load(Ordering::SeqCst),
        1,
        "all 4 pinned follow-ups must replay from SessionDigestBuffer without daemon or network"
    );
    assert_eq!(count_page_cache_files(state.path()), 0);

    // 3. Bare unpinned fetch MUST NOT replay from SessionDigestBuffer.
    let unpinned = fetch_document(&ctx, &doc_url, &outline_opts).await.unwrap();
    assert!(!unpinned.cached);
    assert_eq!(doc_hits.load(Ordering::SeqCst), 2);

    // 4. --no-cache MUST bypass SessionDigestBuffer even with matching expected_sha256.
    let no_cache_out = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some(digest.clone()),
            no_cache: true,
            ..outline_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(!no_cache_out.cached);
    assert_eq!(doc_hits.load(Ordering::SeqCst), 3);

    // 5. Wrong expected_sha256 misses buffer and fails with DigestMismatch.
    let wrong = fetch_document(
        &ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some("0".repeat(64).parse().unwrap()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(wrong, FetchError::DigestMismatch { .. }),
        "got {wrong:?}"
    );
    assert_eq!(doc_hits.load(Ordering::SeqCst), 4);

    // 6. Cache-Control: no-store MUST NEVER be stored in SessionDigestBuffer.
    let ns1 = fetch_document(&ctx, &nostore_url, &outline_opts)
        .await
        .unwrap();
    assert_eq!(nostore_hits.load(Ordering::SeqCst), 1);
    let ns_pin: Sha256Digest = ns1.acquired_sha256.parse().unwrap();
    let ns2 = fetch_document(
        &ctx,
        &nostore_url,
        &FetchOptions {
            expected_sha256: Some(ns_pin),
            ..outline_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(!ns2.cached);
    assert_eq!(nostore_hits.load(Ordering::SeqCst), 2);

    // 7. AuthenticatedContext MUST NEVER read from anonymous SessionDigestBuffer.
    let pin = CookieDomainPin::parse("localhost").unwrap();
    let jar =
        PinnedCookieJar::from_cookie_header_reader(b"session=secret".as_slice(), pin).unwrap();
    let auth_ctx = AuthenticatedContext::new(
        RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            no_web_bot_auth: true,
            cef_renderer_executable: Some(state.path().join("missing-cef")),
            ..Default::default()
        },
        jar,
        None,
    );
    let auth_out = fetch_document(
        &auth_ctx,
        &doc_url,
        &FetchOptions {
            expected_sha256: Some(digest),
            ..outline_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(!auth_out.cached);
    assert_eq!(doc_hits.load(Ordering::SeqCst), 5);

    // 8. LRU eviction caps entries at 8: fetching 9 distinct docs evicts doc 0, while doc 8 stays buffered.
    let mut pins: Vec<(String, Sha256Digest)> = Vec::new();
    for i in 0..9 {
        let u = format!("http://localhost:{}/lru/{i}", addr.port());
        let out = fetch_document(&ctx, &u, &outline_opts).await.unwrap();
        pins.push((u, out.acquired_sha256.parse().unwrap()));
    }
    assert_eq!(lru_hits.load(Ordering::SeqCst), 9);

    let newest = fetch_document(
        &ctx,
        &pins[8].0,
        &FetchOptions {
            expected_sha256: Some(pins[8].1.clone()),
            ..outline_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(newest.cached, "most recent LRU entry must remain buffered");
    assert_eq!(lru_hits.load(Ordering::SeqCst), 9);

    let evicted = fetch_document(
        &ctx,
        &pins[0].0,
        &FetchOptions {
            expected_sha256: Some(pins[0].1.clone()),
            ..outline_opts.clone()
        },
    )
    .await
    .unwrap();
    assert!(
        !evicted.cached,
        "oldest entry beyond 8-entry cap must be evicted"
    );
    assert_eq!(lru_hits.load(Ordering::SeqCst), 10);
    assert_eq!(count_page_cache_files(state.path()), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn c1_session_cef_render_replays_pinned_auto_and_cef_reads_without_re_rendering_or_digest_mismatch(
) {
    assert_session_replays_cef_render(false).await;
}

/// The renderer runs inside the daemon, which must pass on its cookie and `no-store` record.
#[cfg(unix)]
#[tokio::test]
async fn session_replays_a_cef_render_made_by_the_daemon() {
    assert_session_replays_cef_render(true).await;
}

/// Stops the daemon also when a test fails halfway.
#[cfg(unix)]
struct DaemonStopper(std::path::PathBuf);

#[cfg(unix)]
impl Drop for DaemonStopper {
    fn drop(&mut self) {
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
            .args(["daemon", "stop"])
            .env("PLEB_HOME", &self.0)
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Pages that set cookies, forbid storage or lack a full record are rendered again.
#[cfg(unix)]
#[tokio::test]
async fn session_does_not_replay_daemon_renders_with_restricted_custody() {
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let state = TempStateDir::new();
    let renders = state.path().join("renders.txt");
    let renderer = common::write_mock_cef_renderer(state.path(), "", Some(""));
    let script = std::fs::read_to_string(&renderer).unwrap().replace(
        "    sys.stdout.write(json.dumps(hdr)",
        &format!(
            r#"    open({renders:?}, "a").write(req["url"] + "\n")
    html = b"<html><body><main><h1>Prices</h1><p>The starter plan costs 29 dollars a month for each seat.</p></main></body></html>"
    hdr["html_bytes"] = len(html)
    hdr["cache_custody"] = {{"complete": "partial" not in req["url"], "has_no_store": "no-store" in req["url"], "has_set_cookie": "cookie" in req["url"], "redirect_urls": []}}
    sys.stdout.write(json.dumps(hdr)"#
        ),
    );
    common::write_executable(&renderer, &script);
    let server =
        MockHttpServer::spawn(|_| http_response("404 Not Found", "text/plain", &[], b"")).await;
    let _stopper = DaemonStopper(state.path().to_path_buf());
    let ctx = RuntimeContext::new(RuntimeConfig {
        cef_renderer_executable: None,
        use_daemon: true,
        daemon_idle_timeout: Duration::from_secs(30),
        daemon_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
        cef_timeout: Duration::from_secs(10),
        ..common::test_runtime_config(state.path())
    })
    .unwrap();
    for (path, replayed) in [
        ("open", true),
        ("cookie", true),
        ("no-store", false),
        ("partial", false),
    ] {
        let url = format!("http://localhost:{}/{path}", server.addr().port());
        let options = FetchOptions {
            render: RenderMode::Cef,
            ..Default::default()
        };
        let first = fetch_document(&ctx, &url, &options).await.unwrap();
        let second = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                expected_sha256: Some(first.acquired_sha256.parse().unwrap()),
                ..options
            },
        )
        .await
        .unwrap();
        assert_eq!(second.cached, replayed, "{path}");
        let count = std::fs::read_to_string(&renders)
            .unwrap()
            .lines()
            .filter(|line| *line == url)
            .count();
        assert_eq!(count, if replayed { 1 } else { 2 }, "{path}");
    }
}

#[cfg(unix)]
async fn assert_session_replays_cef_render(use_daemon: bool) {
    use std::os::unix::fs::PermissionsExt;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let state = TempStateDir::new();
    let cef_log = state.path().join("cef-renders.txt");
    // Where the daemon looks for its renderer.
    let mock_cef = state.path().join("cef/pleb-renderer");
    std::fs::create_dir_all(mock_cef.parent().unwrap()).unwrap();
    let platform = pleb::transport::cef::expected_platform_sandbox();

    // Dynamic CEF renderer that embeds a monotonically increasing token in every render
    // (modeling dynamic nonces/timestamps on SPAs like HubSpot/Best Buy) and redirects final_url.
    let cef_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "# PLEB_RENDERER_PROTOCOL=v6-meta\n",
            "# PLEB_RENDERER_SANDBOX=sandbox-v1\n",
            "# PLEB_RENDERER_POLICY=egress-v2\n",
            "# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
            "import json, sys\n",
            "sys.stdout.write(json.dumps({{'ready': True, 'protocol': 'v6-meta', 'sandbox_capability': 'sandbox-v1', 'policy_revision': 'egress-v2', 'lifecycle_capability': 'lifecycle-v2', 'renderer_sandbox': {{'verified': True, 'platform': {platform:?}, 'detail': 'mock'}}, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "sys.stdout.flush()\n",
            "count = 0\n",
            "for raw in sys.stdin:\n",
            "    req = json.loads(raw)\n",
            "    count += 1\n",
            "    with open({cef_log:?}, 'a') as f:\n",
            "        f.write(f'render-{{count}}\\n')\n",
            "    html = (\n",
            "        f'<html><head><title>Dynamic Pricing</title></head><body><main>'\n",
            "        f'<h1>Dynamic Pricing</h1>'\n",
            "        f'<h2>Starter Plan</h2><p>Monthly price is $29. Render token: render-token-{{count}}.</p>'\n",
            "        f'<h2>Enterprise Plan</h2><p>Custom SLA with dedicated support and 99.99% uptime guarantee.</p>'\n",
            "        f'</main></body></html>'\n",
            "    ).encode('utf-8')\n",
            "    final_url = req['url'] + '/marketing'\n",
            "    hdr = {{'status_code': 200, 'final_url': final_url, 'html_bytes': len(html), 'error': None, 'error_kind': None, 'cache_custody': {{'complete': True, 'has_no_store': False, 'has_set_cookie': False, 'redirect_urls': [final_url]}}}}\n",
            "    sys.stdout.buffer.write((json.dumps(hdr) + '\\n').encode('utf-8'))\n",
            "    sys.stdout.buffer.write(html)\n",
            "    sys.stdout.buffer.flush()\n",
        ),
        cef_log = cef_log.display().to_string(),
        platform = platform,
    );
    std::fs::write(&mock_cef, cef_script).unwrap();
    std::fs::set_permissions(&mock_cef, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Static server serves a cacheable static HTML version of the same URL so page-cache holds
    // a Fresh static entry (sha_static != sha_cef). Pinned sha_cef reads MUST NOT be shadowed!
    let static_hits = Arc::new(AtomicUsize::new(0));
    let server = MockHttpServer::spawn({
        let static_hits = Arc::clone(&static_hits);
        move |req| match req.route() {
            "/pricing" => {
                static_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "public, max-age=300")],
                    b"<html><head><title>Static Pricing</title></head><body><main><h1>Static Pricing</h1><p>Static copy without dynamic SPA pricing matrix.</p></main></body></html>",
                )
            }
            _ => http_response("404 Not Found", "text/plain", &[], b""),
        }
    })
    .await;
    let url = format!("http://localhost:{}/pricing", server.addr().port());

    let _stopper = use_daemon.then(|| DaemonStopper(state.path().to_path_buf()));
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(10),
        use_daemon,
        daemon_idle_timeout: Duration::from_secs(30),
        daemon_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        // With an explicit renderer, pleb renders in process even when the daemon is in use.
        cef_renderer_executable: (!use_daemon).then_some(mock_cef),
        ..Default::default()
    })
    .unwrap();

    // Seed a Fresh static entry in page-cache first.
    let static_out = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(static_hits.load(Ordering::SeqCst), 1);
    assert!(count_page_cache_files(state.path()) >= 1);

    // 1. Explicit CEF render with scroll_steps=1 produces sha_cef (render #1, render-token-1).
    let cef_first = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cef,
            scroll_steps: 1,
            extract: ExtractOptions {
                outline: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(cef_first.strategy, "cef");
    assert!(!cef_first.cached);
    assert_ne!(cef_first.acquired_sha256, static_out.acquired_sha256);
    let cef_pin: Sha256Digest = cef_first.acquired_sha256.parse().unwrap();

    let count_renders = || -> usize {
        std::fs::read_to_string(&cef_log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    assert_eq!(count_renders(), 1);
    assert_eq!(
        pleb::daemon::daemon_ping(state.path()).await.is_some(),
        use_daemon
    );

    // 2. Pinned follow-up with default render=Auto (and NO scroll_steps!) hits SessionDigestBuffer
    //    despite the Fresh static page-cache entry — zero extra CEF render, zero digest_mismatch.
    let auto_sec = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Auto,
            expected_sha256: Some(cef_pin.clone()),
            extract: ExtractOptions {
                sections: vec!["#2".into()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(auto_sec.cached);
    assert_eq!(auto_sec.strategy, "cef");
    assert_eq!(auto_sec.acquired_sha256, cef_first.acquired_sha256);
    assert!(
        auto_sec.content.contains("render-token-1"),
        "expected buffered render-token-1, got:\n{}",
        auto_sec.content
    );
    assert_eq!(
        count_renders(),
        1,
        "must NOT re-render CEF on pinned auto follow-up"
    );

    // 3. Pinned follow-up with render=Cef also hits SessionDigestBuffer without re-rendering.
    let cef_find = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cef,
            expected_sha256: Some(cef_pin.clone()),
            extract: ExtractOptions {
                find: FindTerms::new(["Enterprise Plan".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(cef_find.cached);
    assert_eq!(cef_find.strategy, "cef");
    assert!(cef_find.content.contains("99.99% uptime guarantee"));
    assert_eq!(
        count_renders(),
        1,
        "must NOT re-render CEF on pinned cef follow-up"
    );

    // 4. Inverse custody guard: render=Cronet MUST NOT receive the buffered CEF entry.
    let cronet_err = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cronet,
            expected_sha256: Some(cef_pin.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(cronet_err, FetchError::DigestMismatch { .. }),
        "render=Cronet must reject CEF session buffer entry and mismatch static digest; got {cronet_err:?}"
    );
    assert_eq!(count_renders(), 1);

    // 5. Inverse custody guard: --no-cache MUST bypass SessionDigestBuffer, triggering render #2
    //    (render-token-2) and surfacing DigestMismatch against sha_cef.
    let no_cache_err = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            render: RenderMode::Cef,
            no_cache: true,
            expected_sha256: Some(cef_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(no_cache_err, FetchError::DigestMismatch { .. }),
        "--no-cache must bypass CEF session buffer and hit fresh render #2; got {no_cache_err:?}"
    );
    assert_eq!(count_renders(), 2);
}

/// What CEF returns for a PDF: the frame of Chromium's viewer, without the document's text.
#[cfg(unix)]
#[tokio::test]
async fn pdf_opened_by_the_browser_is_read_over_the_network() {
    use std::os::unix::fs::PermissionsExt;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let state = TempStateDir::new();
    let mock_cef = state.path().join("mock-pleb-renderer");
    let script = r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
sys.stdout.write(json.dumps({"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v2", "lifecycle_capability": "lifecycle-v2", "renderer_sandbox": {"verified": True, "platform": "PLATFORM", "detail": "mock"}, "error": None, "error_kind": None}) + "\n")
sys.stdout.flush()
viewer = '<html><head>\n    <link rel="stylesheet" href="chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/pdf_embedder.css">\n  </head>\n  <body>\n    \n  \n\n</body></html>'
article = '<html><body><main><h1>Viewer internals</h1><p>Chromium loads chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/pdf_embedder.css.</p>' + '<p>Explanation of the frame.</p>' + '</main></body></html>'
for raw in sys.stdin:
    url = json.loads(raw)["url"]
    html = (article if url.endswith("/article") else viewer).encode()
    final_url = url.replace("/opens-relay", "/relay").replace("/opens-refused", "/refused.pdf")
    sys.stdout.buffer.write((json.dumps({"status_code": 200, "final_url": final_url, "html_bytes": len(html), "error": None, "error_kind": None}) + "\n").encode() + html)
    sys.stdout.buffer.flush()
"#
    .replace("PLATFORM", pleb::transport::cef::expected_platform_sandbox());
    std::fs::write(&mock_cef, script).unwrap();
    std::fs::set_permissions(&mock_cef, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pdf = common::build_minimal_text_pdf(&["Coil current is 185 milliamps."]);
    let server = MockHttpServer::spawn(move |req| match req.route() {
        "/relay" => http_response("200 OK", "application/pdf", &[], &pdf),
        "/opens-relay" | "/opens-refused" => http_response(
            "200 OK",
            "text/html",
            &[("Cache-Control", "max-age=300")],
            b"<html><body><div id=\"root\"></div><script>location.href = '/relay'</script></body></html>",
        ),
        _ => http_response("403 Forbidden", "text/plain", &[], b"Forbidden"),
    })
    .await;
    let base = format!("http://localhost:{}", server.addr().port());
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(10),
        use_daemon: false,
        no_web_bot_auth: true,
        pdf_worker_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
        cef_renderer_executable: Some(mock_cef),
        ..Default::default()
    })
    .unwrap();
    let options = FetchOptions {
        render: RenderMode::Cef,
        extract: ExtractOptions {
            find: FindTerms::new(["185 milliamps".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };

    let read = fetch_document(&ctx, &format!("{base}/relay"), &options)
        .await
        .unwrap();
    assert_eq!(read.content_type.as_deref(), Some("application/pdf"));
    let find = read.find_result.unwrap();
    assert_eq!(find.total_matches, 1);
    assert!(!find.certified_absent);

    // A page may open the PDF by script, which only the browser follows.
    for render in [RenderMode::Cef, RenderMode::Auto] {
        let opened = fetch_document(
            &ctx,
            &format!("{base}/opens-relay"),
            &FetchOptions {
                render,
                ..options.clone()
            },
        )
        .await
        .unwrap();
        assert_eq!(opened.final_url, format!("{base}/relay"), "{render:?}");
        assert_eq!(opened.find_result.unwrap().total_matches, 1, "{render:?}");
        let refused = fetch_document(
            &ctx,
            &format!("{base}/opens-refused"),
            &FetchOptions {
                render,
                ..options.clone()
            },
        )
        .await;
        assert_eq!(
            refused.unwrap_err().error_url(),
            Some(format!("{base}/refused.pdf").as_str())
        );
    }

    // A PDF says nothing about what the host's pages need.
    let site = pleb::policy::SiteCache::key(&url::Url::parse(&base).unwrap());
    ctx.site_cache.record(&site, "cef");
    let automatic = FetchOptions {
        render: RenderMode::Auto,
        ..options.clone()
    };
    fetch_document(&ctx, &format!("{base}/relay"), &automatic)
        .await
        .unwrap();
    assert!(ctx.site_cache.get(&site).is_some());

    let refused = fetch_document(&ctx, &format!("{base}/refused.pdf"), &options).await;
    assert!(
        matches!(
            refused,
            Err(FetchError::Blocked { .. } | FetchError::HttpError { .. })
        ),
        "the empty viewer must not stand in for a PDF the server refused: {refused:?}"
    );

    let article = fetch_document(
        &ctx,
        &format!("{base}/article"),
        &FetchOptions {
            render: RenderMode::Cef,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(article.strategy, "cef");
    assert!(article.content.contains("Explanation of the frame."));
}

#[tokio::test]
async fn c1_session_digest_buffer_matches_final_url_after_safe_redirect_and_keeps_custody_guards() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let safe_redir_hits = Arc::new(AtomicUsize::new(0));
    let safe_target_hits = Arc::new(AtomicUsize::new(0));
    let nostore_redir_hits = Arc::new(AtomicUsize::new(0));
    let nostore_target_hits = Arc::new(AtomicUsize::new(0));
    let mirror_redir_hits = Arc::new(AtomicUsize::new(0));
    let mirror_html_hits = Arc::new(AtomicUsize::new(0));
    let mirror_md_hits = Arc::new(AtomicUsize::new(0));
    let server = MockHttpServer::spawn({
        let safe_redir_hits = Arc::clone(&safe_redir_hits);
        let safe_target_hits = Arc::clone(&safe_target_hits);
        let nostore_redir_hits = Arc::clone(&nostore_redir_hits);
        let nostore_target_hits = Arc::clone(&nostore_target_hits);
        let mirror_redir_hits = Arc::clone(&mirror_redir_hits);
        let mirror_html_hits = Arc::clone(&mirror_html_hits);
        let mirror_md_hits = Arc::clone(&mirror_md_hits);
        move |req| match req.route() {
            "/go-safe" => {
                safe_redir_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "302 Found",
                    "text/plain",
                    &[
                        ("Location", "/final-safe"),
                        ("Cache-Control", "private, max-age=60"),
                    ],
                    b"",
                )
            }
            "/final-safe" => {
                safe_target_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "private, no-cache")],
                    b"<html><head><title>Safe Final</title></head><body><main><h1>Safe Final</h1><h2>Section A</h2><p>Canonical token alpha-9.</p></main></body></html>",
                )
            }
            "/go-nostore" => {
                nostore_redir_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "302 Found",
                    "text/plain",
                    &[
                        ("Location", "/final-nostore"),
                        ("Cache-Control", "no-store"),
                    ],
                    b"",
                )
            }
            "/final-nostore" => {
                nostore_target_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "private, no-cache")],
                    b"<html><head><title>NoStore Final</title></head><body><main><h1>NoStore Final</h1><p>Never buffer across no-store hop.</p></main></body></html>",
                )
            }
            "/go-mirror" => {
                mirror_redir_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "302 Found",
                    "text/plain",
                    &[
                        ("Location", "/guide.html"),
                        ("Cache-Control", "private, max-age=60"),
                    ],
                    b"",
                )
            }
            "/guide.html" => {
                mirror_html_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[
                        ("Cache-Control", "private, no-cache"),
                        ("Link", "</guide.md>; rel=\"alternate\"; type=\"text/markdown\""),
                    ],
                    b"<html><head><title>Guide</title></head><body><main><h1>Guide</h1><p>Literal HTML token.</p></main></body></html>",
                )
            }
            "/guide.md" => {
                mirror_md_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "200 OK",
                    "text/markdown; charset=utf-8",
                    &[("Cache-Control", "private, no-cache")],
                    b"# Guide\n\nMirror markdown token.\n",
                )
            }
            _ => http_response("404 Not Found", "text/plain", &[], b"not found"),
        }
    })
    .await;
    let addr = server.addr();
    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        cef_renderer_executable: Some(state.path().join("missing-cef")),
        ..Default::default()
    })
    .unwrap();

    let go_safe = format!("http://localhost:{}/go-safe", addr.port());
    let final_safe = format!("http://localhost:{}/final-safe", addr.port());
    let final_safe_frag = format!("{final_safe}#section-a");
    let go_nostore = format!("http://localhost:{}/go-nostore", addr.port());
    let final_nostore = format!("http://localhost:{}/final-nostore", addr.port());
    let go_mirror = format!("http://localhost:{}/go-mirror", addr.port());
    let guide_html = format!("http://localhost:{}/guide.html", addr.port());

    // 1. Safe redirect A -> B buffers with request_url=A, final_url=B; pinning B (with or without
    //    fragment) reuses the buffered entry with zero extra origin hits and zero disk writes.
    let first = fetch_document(&ctx, &go_safe, &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(first.final_url, final_safe);
    assert_eq!(safe_redir_hits.load(Ordering::SeqCst), 1);
    assert_eq!(safe_target_hits.load(Ordering::SeqCst), 1);
    assert_eq!(count_page_cache_files(state.path()), 0);
    let safe_pin: Sha256Digest = first.acquired_sha256.parse().unwrap();

    let via_final = fetch_document(
        &ctx,
        &final_safe_frag,
        &FetchOptions {
            expected_sha256: Some(safe_pin.clone()),
            extract: ExtractOptions {
                find: FindTerms::new(["alpha-9".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(via_final.cached);
    assert_eq!(via_final.final_url, final_safe_frag);
    assert_eq!(via_final.find_result.unwrap().total_matches, 1);
    assert_eq!(safe_redir_hits.load(Ordering::SeqCst), 1);
    assert_eq!(safe_target_hits.load(Ordering::SeqCst), 1);

    // 2. Inverse: no_cache bypasses final_url lookup.
    let uncached = fetch_document(
        &ctx,
        &final_safe,
        &FetchOptions {
            no_cache: true,
            expected_sha256: Some(safe_pin.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!uncached.cached);
    assert_eq!(safe_target_hits.load(Ordering::SeqCst), 2);

    // 3. Inverse: wrong expected_sha256 fails closed with DigestMismatch instead of reusing B.
    let bad_pin: Sha256Digest = "0".repeat(64).parse().unwrap();
    let mismatch = fetch_document(
        &ctx,
        &final_safe,
        &FetchOptions {
            expected_sha256: Some(bad_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(mismatch, FetchError::DigestMismatch { .. }));
    assert_eq!(safe_target_hits.load(Ordering::SeqCst), 3);

    // 4. Inverse: Cache-Control: no-store on the 302 redirect hop prevents buffering even when 200
    //    target allows private, no-cache.
    let ns_first = fetch_document(&ctx, &go_nostore, &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(ns_first.final_url, final_nostore);
    assert_eq!(nostore_redir_hits.load(Ordering::SeqCst), 1);
    assert_eq!(nostore_target_hits.load(Ordering::SeqCst), 1);
    let ns_pin: Sha256Digest = ns_first.acquired_sha256.parse().unwrap();
    let ns_second = fetch_document(
        &ctx,
        &final_nostore,
        &FetchOptions {
            expected_sha256: Some(ns_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!ns_second.cached, "no-store redirect hop must never buffer");
    assert_eq!(nostore_target_hits.load(Ordering::SeqCst), 2);

    // 5. Inverse: markdown_mirror buffered under /go-mirror -> /guide.html must NOT serve a
    //    source=Literal pinned request to /guide.html.
    let m_first = fetch_document(&ctx, &go_mirror, &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(m_first.strategy, "markdown_mirror");
    assert_eq!(mirror_redir_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_html_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mirror_md_hits.load(Ordering::SeqCst), 1);
    let m_pin: Sha256Digest = m_first.acquired_sha256.parse().unwrap();
    let literal_err = fetch_document(
        &ctx,
        &guide_html,
        &FetchOptions {
            source: pleb::policy::SourceMode::Literal,
            expected_sha256: Some(m_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(literal_err, FetchError::DigestMismatch { .. }),
        "source=Literal must reject buffered markdown_mirror entry; got {literal_err:?}"
    );
    assert_eq!(mirror_html_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn p0_1_session_buffer_respects_no_cache_revalidation_and_session_clear() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let doc_hits = Arc::new(AtomicUsize::new(0));
    let private_hits = Arc::new(AtomicUsize::new(0));
    let server = MockHttpServer::spawn({
        let doc_hits = Arc::clone(&doc_hits);
        let private_hits = Arc::clone(&private_hits);
        move |req| match req.route() {
            "/changing" => {
                let n = doc_hits.fetch_add(1, Ordering::SeqCst) + 1;
                let body = if n == 1 {
                    "<html><body><main><h1>Doc</h1><p>Version one body.</p></main></body></html>"
                } else {
                    "<html><body><main><h1>Doc</h1><p>Version two body.</p></main></body></html>"
                };
                http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "no-cache"), ("ETag", "\"v1\"")],
                    body.as_bytes(),
                )
            }
            "/clearable" => {
                private_hits.fetch_add(1, Ordering::SeqCst);
                http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[
                        ("Cache-Control", "private, no-cache"),
                        ("Set-Cookie", "sid=1; Path=/"),
                    ],
                    b"<html><body><main><h1>Clearable</h1><p>Session buffered copy.</p></main></body></html>",
                )
            }
            _ => http_response("404 Not Found", "text/plain", &[], b"not found"),
        }
    })
    .await;

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        cef_renderer_executable: Some(state.path().join("missing-cef")),
        ..Default::default()
    })
    .unwrap();

    // 1. Stale `no-cache` page-cache entry MUST revalidate rather than hitting SessionDigestBuffer.
    let changing_url = format!("http://localhost:{}/changing", server.addr().port());
    let first = fetch_document(&ctx, &changing_url, &FetchOptions::default())
        .await
        .unwrap();
    let pin: Sha256Digest = first.acquired_sha256.parse().unwrap();
    let err = fetch_document(
        &ctx,
        &changing_url,
        &FetchOptions {
            expected_sha256: Some(pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, FetchError::DigestMismatch { .. }),
        "changed no-cache page must fail with DigestMismatch: {err:?}"
    );
    assert_eq!(doc_hits.load(Ordering::SeqCst), 2);

    // 2. `pleb session clear` bumps page-cache.gen and invalidates in-process SessionDigestBuffer.
    let clearable_url = format!("http://localhost:{}/clearable", server.addr().port());
    let c1 = fetch_document(&ctx, &clearable_url, &FetchOptions::default())
        .await
        .unwrap();
    let c_pin: Sha256Digest = c1.acquired_sha256.parse().unwrap();
    let c2 = fetch_document(
        &ctx,
        &clearable_url,
        &FetchOptions {
            expected_sha256: Some(c_pin.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(c2.cached);
    assert_eq!(private_hits.load(Ordering::SeqCst), 1);

    pleb::context::clear_session_state(state.path(), false).unwrap();

    let c3 = fetch_document(
        &ctx,
        &clearable_url,
        &FetchOptions {
            expected_sha256: Some(c_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        !c3.cached,
        "session clear must invalidate buffered SessionDigestBuffer entries"
    );
    assert_eq!(private_hits.load(Ordering::SeqCst), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn p0_03_cef_session_reuse_enforces_cache_custody_robots_chain_and_prior_http_no_store() {
    use std::os::unix::fs::PermissionsExt;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let state = TempStateDir::new();
    let cef_log = state.path().join("cef-custody-renders.txt");
    let mock_cef = state.path().join("mock-pleb-renderer-custody");
    let platform = pleb::transport::cef::expected_platform_sandbox();

    let cef_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "# PLEB_RENDERER_PROTOCOL=v6-meta\n",
            "# PLEB_RENDERER_SANDBOX=sandbox-v1\n",
            "# PLEB_RENDERER_POLICY=egress-v2\n",
            "# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
            "import json, sys\n",
            "sys.stdout.write(json.dumps({{'ready': True, 'protocol': 'v6-meta', 'sandbox_capability': 'sandbox-v1', 'policy_revision': 'egress-v2', 'lifecycle_capability': 'lifecycle-v2', 'renderer_sandbox': {{'verified': True, 'platform': {platform:?}, 'detail': 'mock'}}, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "sys.stdout.flush()\n",
            "count = 0\n",
            "for raw in sys.stdin:\n",
            "    req = json.loads(raw)\n",
            "    url = req['url']\n",
            "    count += 1\n",
            "    with open({cef_log:?}, 'a') as f:\n",
            "        f.write(f'{{url}}\\n')\n",
            "    html = f'<html><body><main><h1>Page</h1><p>Render {{count}} for {{url}}.</p></main></body></html>'.encode('utf-8')\n",
            "    hdr = {{'status_code': 200, 'final_url': url, 'html_bytes': len(html), 'error': None, 'error_kind': None}}\n",
            "    if '/nostore' in url:\n",
            "        hdr['cache_custody'] = {{'complete': True, 'has_no_store': True, 'has_set_cookie': False, 'redirect_urls': []}}\n",
            "    elif '/setcookie' in url:\n",
            "        hdr['cache_custody'] = {{'complete': True, 'has_no_store': False, 'has_set_cookie': True, 'redirect_urls': []}}\n",
            "    elif '/incomplete' in url:\n",
            "        hdr['cache_custody'] = {{'complete': False, 'has_no_store': False, 'has_set_cookie': False, 'redirect_urls': []}}\n",
            "    elif '/omitted' in url:\n",
            "        pass\n",
            "    elif '/redir-blocked' in url:\n",
            "        base = url.rsplit('/redir-blocked', 1)[0]\n",
            "        final_url = base + '/dest'\n",
            "        hdr['final_url'] = final_url\n",
            "        hdr['cache_custody'] = {{'complete': True, 'has_no_store': False, 'has_set_cookie': False, 'redirect_urls': [base + '/disallowed-mid', final_url]}}\n",
            "    elif '/redir-empty' in url:\n",
            "        base = url.rsplit('/redir-empty', 1)[0]\n",
            "        hdr['final_url'] = base + '/dest'\n",
            "        hdr['cache_custody'] = {{'complete': True, 'has_no_store': False, 'has_set_cookie': False, 'redirect_urls': []}}\n",
            "    else:\n",
            "        hdr['cache_custody'] = {{'complete': True, 'has_no_store': False, 'has_set_cookie': False, 'redirect_urls': []}}\n",
            "    sys.stdout.buffer.write((json.dumps(hdr) + '\\n').encode('utf-8'))\n",
            "    sys.stdout.buffer.write(html)\n",
            "    sys.stdout.buffer.flush()\n",
        ),
        cef_log = cef_log.display().to_string(),
        platform = platform,
    );
    std::fs::write(&mock_cef, cef_script).unwrap();
    std::fs::set_permissions(&mock_cef, std::fs::Permissions::from_mode(0o755)).unwrap();

    let server = MockHttpServer::spawn(|req| match req.route() {
        "/robots.txt" => http_response(
            "200 OK",
            "text/plain",
            &[],
            b"User-agent: *\nDisallow: /disallowed-mid\nAllow: /\n",
        ),
        "/http-nostore-block" => http_response(
            "403 Forbidden",
            "text/html",
            &[("Cache-Control", "no-store")],
            b"<html><body><p>Forbidden</p></body></html>",
        ),
        _ => http_response("404 Not Found", "text/plain", &[], b""),
    })
    .await;
    let base = format!("http://localhost:{}", server.addr().port());

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(10),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        cef_renderer_executable: Some(mock_cef),
        ..Default::default()
    })
    .unwrap();

    let count_for = |suffix: &str| -> usize {
        std::fs::read_to_string(&cef_log)
            .map(|s| s.lines().filter(|l| l.ends_with(suffix)).count())
            .unwrap_or(0)
    };

    // 1. Disallowed custody variants (no-store, incomplete, omitted) MUST NOT buffer;
    //    Set-Cookie IS admitted to the session-private buffer (matching plain HTTP) while
    //    staying excluded from shared/disk caches.
    for path in ["/nostore", "/incomplete", "/omitted"] {
        let url = format!("{base}{path}");
        let first = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                render: RenderMode::Cef,
                respect_robots: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let pin: Sha256Digest = first.acquired_sha256.parse().unwrap();
        let err = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                render: RenderMode::Cef,
                respect_robots: false,
                expected_sha256: Some(pin),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, FetchError::DigestMismatch { .. }),
            "path={path} must not replay from SessionDigestBuffer; got {err:?}"
        );
        assert_eq!(count_for(path), 2, "path={path} must re-render");
    }

    // 1b. Set-Cookie CEF renders ARE admitted to the session-private in-memory buffer for
    //     expected_sha256 follow-ups in the same session, while remaining excluded from disk cache.
    let cookie_url = format!("{base}/setcookie");
    let cookie_first = fetch_document(
        &ctx,
        &cookie_url,
        &FetchOptions {
            render: RenderMode::Cef,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let cookie_pin: Sha256Digest = cookie_first.acquired_sha256.parse().unwrap();
    let cookie_second = fetch_document(
        &ctx,
        &cookie_url,
        &FetchOptions {
            render: RenderMode::Cef,
            respect_robots: false,
            expected_sha256: Some(cookie_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        cookie_second.cached,
        "Set-Cookie CEF render should replay from session-private buffer"
    );
    assert_eq!(
        count_for("/setcookie"),
        1,
        "Set-Cookie CEF render must not re-render on pinned follow-up"
    );
    assert!(
        !state.path().join("page-cache").exists()
            || std::fs::read_dir(state.path().join("page-cache"))
                .map(|mut d| d.next().is_none())
                .unwrap_or(true),
        "Set-Cookie CEF render must never enter disk page-cache"
    );

    // 2. CEF redirect chain enforces robots.txt on intermediate URLs.
    let redir_blocked = format!("{base}/redir-blocked");
    let rb_first = fetch_document(
        &ctx,
        &redir_blocked,
        &FetchOptions {
            render: RenderMode::Cef,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let rb_pin: Sha256Digest = rb_first.acquired_sha256.parse().unwrap();
    let rb_err = fetch_document(
        &ctx,
        &redir_blocked,
        &FetchOptions {
            render: RenderMode::Cef,
            respect_robots: true,
            expected_sha256: Some(rb_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(rb_err, FetchError::RobotsDisallowed { .. }),
        "intermediate robots-disallowed CEF redirect must fail closed: {rb_err:?}"
    );

    // 3. CEF redirect with empty redirect_urls must not replay under respect_robots=true.
    let redir_empty = format!("{base}/redir-empty");
    let re_first = fetch_document(
        &ctx,
        &redir_empty,
        &FetchOptions {
            render: RenderMode::Cef,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let re_pin: Sha256Digest = re_first.acquired_sha256.parse().unwrap();
    let re_err = fetch_document(
        &ctx,
        &redir_empty,
        &FetchOptions {
            render: RenderMode::Cef,
            respect_robots: true,
            expected_sha256: Some(re_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(re_err, FetchError::DigestMismatch { .. }),
        "CEF redirect lacking redirect_urls must miss buffer under respect_robots: {re_err:?}"
    );

    // 4. Prior static HTTP 403 with Cache-Control: no-store escalating to clean CEF render MUST NOT buffer.
    let block_url = format!("{base}/http-nostore-block");
    let b_first = fetch_document(
        &ctx,
        &block_url,
        &FetchOptions {
            render: RenderMode::Auto,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(b_first.strategy, "cef");
    let b_pin: Sha256Digest = b_first.acquired_sha256.parse().unwrap();
    let b_err = fetch_document(
        &ctx,
        &block_url,
        &FetchOptions {
            render: RenderMode::Auto,
            respect_robots: false,
            expected_sha256: Some(b_pin),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(b_err, FetchError::DigestMismatch { .. }),
        "prior static HTTP no-store must block CEF session buffering; got {b_err:?}"
    );
    assert_eq!(count_for("/http-nostore-block"), 2);
}

#[tokio::test]
async fn c1_in_flight_singleflight_coalesces_concurrent_reads_and_respects_custody() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let state = TempStateDir::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let shareable_hits = Arc::new(AtomicUsize::new(0));
    let nostore_hits = Arc::new(AtomicUsize::new(0));
    let setcookie_hits = Arc::new(AtomicUsize::new(0));
    let fail_once_hits = Arc::new(AtomicUsize::new(0));

    let sh_c = Arc::clone(&shareable_hits);
    let ns_c = Arc::clone(&nostore_hits);
    let sc_c = Arc::clone(&setcookie_hits);
    let fo_c = Arc::clone(&fail_once_hits);

    let _server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let sh = Arc::clone(&sh_c);
            let ns = Arc::clone(&ns_c);
            let sc = Arc::clone(&sc_c);
            let fo = Arc::clone(&fo_c);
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
                tokio::time::sleep(Duration::from_millis(120)).await;
                let (status, extra_hdr, body) = match path {
                    "/shareable" => {
                        let c = sh.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            "200 OK",
                            "Cache-Control: private, no-cache\r\n",
                            format!(
                                "<html><body><main><h1>Spec</h1><p>Concurrent body hit {c} with enough prose for complete classification.</p></main></body></html>"
                            ),
                        )
                    }
                    "/no-store" => {
                        let c = ns.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            "200 OK",
                            "Cache-Control: no-store\r\n",
                            format!(
                                "<html><body><main><h1>Secret</h1><p>No-store response {c} must never coalesce across callers.</p></main></body></html>"
                            ),
                        )
                    }
                    "/set-cookie" => {
                        let c = sc.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            "200 OK",
                            "Set-Cookie: sid=abc; Path=/\r\nCache-Control: private\r\n",
                            format!(
                                "<html><body><main><h1>Cookie</h1><p>Cookie-scoped response {c} must not share unpinned.</p></main></body></html>"
                            ),
                        )
                    }
                    "/fail-once" => {
                        let c = fo.fetch_add(1, Ordering::SeqCst) + 1;
                        if c == 1 {
                            (
                                "500 Internal Server Error",
                                "Cache-Control: no-store\r\n",
                                "<html><body>error</body></html>".to_string(),
                            )
                        } else {
                            (
                                "200 OK",
                                "Cache-Control: private, no-cache\r\n",
                                "<html><body><main><h1>Recovered</h1><p>Follower succeeded independently after leader failed.</p></main></body></html>".to_string(),
                            )
                        }
                    }
                    _ => ("404 Not Found", "", "not found".to_string()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{extra_hdr}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            no_web_bot_auth: true,
            use_daemon: false,
            allow_local_page_cache_for_tests: false,
            cef_renderer_executable: Some(state.path().join("missing-cef")),
            ..Default::default()
        })
        .unwrap(),
    );

    // 1. Positive: 3 concurrent identical unpinned reads coalesce into ONE network hit.
    let default_opts = FetchOptions::default();
    let share_url = format!("http://localhost:{}/shareable", addr.port());
    let mut f_opts_a = FetchOptions::default();
    f_opts_a.extract.find = FindTerms::new(["Concurrent body".to_string()]);
    let mut f_opts_b = FetchOptions::default();
    f_opts_b.extract.focus = Some("complete classification".into());
    let (r1, r2, r3) = tokio::join!(
        fetch_document(&ctx, &share_url, &default_opts),
        fetch_document(&ctx, &share_url, &f_opts_a),
        fetch_document(&ctx, &share_url, &f_opts_b),
    );
    let (r1, r2, r3) = (r1.unwrap(), r2.unwrap(), r3.unwrap());
    assert_eq!(
        shareable_hits.load(Ordering::SeqCst),
        1,
        "3 concurrent identical reads must hit the origin exactly once"
    );
    assert_eq!(r1.acquired_sha256, r2.acquired_sha256);
    assert_eq!(r1.acquired_sha256, r3.acquired_sha256);
    assert!(r2.content.contains("Concurrent body"));
    assert!(r3.content.contains("complete classification"));
    let cached_count = [&r1, &r2, &r3].iter().filter(|r| r.cached).count();
    assert_eq!(
        cached_count, 2,
        "exactly 1 leader (cached=false) and 2 followers (cached=true)"
    );

    // 2. Inverse: sequential bare unpinned read STILL hits the origin (no stale unpinned replay).
    let seq = fetch_document(&ctx, &share_url, &default_opts)
        .await
        .unwrap();
    assert!(!seq.cached);
    assert_eq!(shareable_hits.load(Ordering::SeqCst), 2);

    // 3. Inverse: --no-cache bypasses singleflight even while concurrent.
    let nocache_opts = FetchOptions {
        no_cache: true,
        ..Default::default()
    };
    let (nc1, nc2) = tokio::join!(
        fetch_document(&ctx, &share_url, &nocache_opts),
        fetch_document(&ctx, &share_url, &nocache_opts),
    );
    assert!(!nc1.unwrap().cached);
    assert!(!nc2.unwrap().cached);
    assert_eq!(shareable_hits.load(Ordering::SeqCst), 4);

    // 4. Inverse: Cache-Control: no-store MUST NOT share across concurrent callers.
    let ns_url = format!("http://localhost:{}/no-store", addr.port());
    let (ns1, ns2) = tokio::join!(
        fetch_document(&ctx, &ns_url, &default_opts),
        fetch_document(&ctx, &ns_url, &default_opts),
    );
    let (ns1, ns2) = (ns1.unwrap(), ns2.unwrap());
    assert!(!ns1.cached && !ns2.cached);
    assert_eq!(
        nostore_hits.load(Ordering::SeqCst),
        2,
        "no-store must force follower to fetch independently"
    );
    assert_ne!(ns1.acquired_sha256, ns2.acquired_sha256);

    // 5. Inverse: Set-Cookie MUST NOT share unpinned across concurrent callers.
    let sc_url = format!("http://localhost:{}/set-cookie", addr.port());
    let (sc1, sc2) = tokio::join!(
        fetch_document(&ctx, &sc_url, &default_opts),
        fetch_document(&ctx, &sc_url, &default_opts),
    );
    let (sc1, sc2) = (sc1.unwrap(), sc2.unwrap());
    assert!(!sc1.cached && !sc2.cached);
    assert_eq!(
        setcookie_hits.load(Ordering::SeqCst),
        2,
        "Set-Cookie must refuse unpinned in-flight coalescing"
    );

    // 6. Inverse: leader error (HTTP 500) wakes follower cleanly without hanging or poisoning.
    let fo_url = format!("http://localhost:{}/fail-once", addr.port());
    let (fo1, fo2) = tokio::join!(fetch_document(&ctx, &fo_url, &default_opts), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        fetch_document(&ctx, &fo_url, &default_opts).await
    });
    assert!(fo1.is_err(), "leader receives the 500 error");
    let fo2 = fo2.expect("follower must fall through and succeed independently");
    assert!(!fo2.cached);
    assert!(fo2.content.contains("Follower succeeded independently"));
    assert_eq!(fail_once_hits.load(Ordering::SeqCst), 2);

    // 7. Inverse: AuthenticatedContext concurrent fetch NEVER shares with anonymous leader.
    let pin = CookieDomainPin::parse("localhost").unwrap();
    let jar =
        PinnedCookieJar::from_cookie_header_reader(b"session=secret".as_slice(), pin).unwrap();
    let auth_ctx = AuthenticatedContext::new(ctx.config.clone(), jar, None);
    let before_auth = shareable_hits.load(Ordering::SeqCst);
    let (anon_r, auth_r) = tokio::join!(
        fetch_document(&ctx, &share_url, &default_opts),
        fetch_document(&auth_ctx, &share_url, &default_opts),
    );
    assert!(!anon_r.unwrap().cached);
    assert!(!auth_r.unwrap().cached);
    assert_eq!(
        shareable_hits.load(Ordering::SeqCst),
        before_auth + 2,
        "authenticated fetch must never coalesce with anonymous leader"
    );
}

/// Every store shares a page between all fragments of its address. Each read must still
/// report the address that a fetch of its own would have reached.
#[tokio::test]
async fn reused_pages_report_the_fragment_of_each_request() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");
    let server = MockHttpServer::spawn(|req| {
        let moved = |to| http_response("302 Found", "", &[("Location", to)], b"");
        let control = match req.route() {
            "/public" => "public, max-age=600",
            "/stale" | "/stale-then-moved" => "public, max-age=0",
            "/private" => "private, no-cache",
            "/moved" => return moved("/private"),
            "/moved-public" => return moved("/public"),
            "/named" => return moved("/private#own"),
            _ => return http_response("404 Not Found", "", &[], b""),
        };
        let headers = [("Cache-Control", control), ("ETag", "\"v1\"")];
        if req.header("if-none-match").is_some() {
            if req.route() == "/stale-then-moved" {
                return moved("/public");
            }
            return http_response("304 Not Modified", "", &headers, b"");
        }
        let prose = "Calibrated relays keep their rating after the coil has cooled. ".repeat(8);
        let body = format!(
            "<title>Relays</title><main><h1>Relays</h1><p>{prose}</p><h2 id=errors>Errors</h2>\
             <p>{prose}</p><h2 id=limits>Limits</h2><p>{prose}</p></main>"
        );
        http_response("200 OK", "text/html", &headers, body.as_bytes())
    })
    .await;
    let context = |state: &TempStateDir, use_daemon| {
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            use_daemon,
            daemon_idle_timeout: Duration::from_secs(30),
            daemon_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
            cef_renderer_executable: Some(state.path().join("missing-cef")),
            no_web_bot_auth: true,
            allow_local_page_cache_for_tests: true,
            ..Default::default()
        })
        .unwrap()
    };
    let mut wrong = Vec::new();
    let mut check = |case: &str, out: &FetchOutput, cached: bool, expected: &str| {
        if out.final_url != server.url(expected) || out.cached != cached {
            let (got, reused) = (&out.final_url, out.cached);
            wrong.push(format!(
                "{case}: {got} (cached {reused}), not {expected} ({cached})"
            ));
        }
    };

    // Each case reads the first address from the origin and the others from a store.
    type Reads = &'static [(&'static str, &'static str)];
    let cases: [(&str, bool, Reads); 6] = [
        (
            "disk",
            false,
            &[
                ("/public#errors", "/public#errors"),
                ("/public#limits", "/public#limits"),
                ("/public", "/public"),
            ],
        ),
        (
            "disk, redirected",
            false,
            &[
                ("/moved-public", "/public"),
                ("/moved-public#limits", "/public#limits"),
            ],
        ),
        (
            "disk, revalidated",
            false,
            &[
                ("/stale#errors", "/stale#errors"),
                ("/stale#limits", "/stale#limits"),
                ("/stale", "/stale"),
            ],
        ),
        (
            "session",
            true,
            &[
                ("/private#errors", "/private#errors"),
                ("/private#limits", "/private#limits"),
                ("/private", "/private"),
            ],
        ),
        (
            "session, redirected",
            true,
            &[
                ("/moved#errors", "/private#errors"),
                ("/moved#limits", "/private#limits"),
                ("/private#errors", "/private#errors"),
                ("/private", "/private"),
            ],
        ),
        (
            "session, redirect with a fragment",
            true,
            &[
                ("/named#errors", "/private#own"),
                ("/named#limits", "/private#own"),
                ("/private#limits", "/private#limits"),
                ("/private", "/private"),
            ],
        ),
    ];
    for respect_robots in [false, true] {
        for (case, pinned, reads) in cases {
            let state = TempStateDir::new();
            let ctx = context(&state, false);
            let mut digest = None;
            for (url, expected) in reads {
                let options = FetchOptions {
                    respect_robots,
                    expected_sha256: digest.clone().filter(|_| pinned),
                    ..Default::default()
                };
                let out = fetch_document(&ctx, &server.url(url), &options)
                    .await
                    .unwrap();
                let case = format!("{case}, robots {respect_robots}");
                check(&case, &out, digest.is_some(), expected);
                digest = Some(out.acquired_sha256.parse().unwrap());
            }
        }
    }

    let state = TempStateDir::new();
    let ctx = context(&state, false);
    let options = FetchOptions::default();
    let (errors, limits) = (server.url("/moved#errors"), server.url("/moved#limits"));
    let (errors, limits) = tokio::join!(
        fetch_document(&ctx, &errors, &options),
        fetch_document(&ctx, &limits, &options),
    );
    let (errors, limits) = (errors.unwrap(), limits.unwrap());
    // Either one can lead.
    let errors_led = limits.cached;
    check("in flight", &errors, !errors_led, "/private#errors");
    check("in flight", &limits, errors_led, "/private#limits");

    let state = TempStateDir::new();
    let ctx = context(&state, false);
    for (url, expected) in [
        ("/stale-then-moved#errors", "/stale-then-moved#errors"),
        ("/stale-then-moved#limits", "/public#limits"),
    ] {
        let out = fetch_document(&ctx, &server.url(url), &options)
            .await
            .unwrap();
        check("moved since stored", &out, false, expected);
    }

    // Only the daemon connects these two contexts.
    let state = TempStateDir::new();
    let first = fetch_document(
        &context(&state, true),
        &server.url("/moved#errors"),
        &options,
    )
    .await
    .unwrap();
    let pinned = FetchOptions {
        expected_sha256: Some(first.acquired_sha256.parse().unwrap()),
        ..Default::default()
    };
    let second = fetch_document(
        &context(&state, true),
        &server.url("/moved#limits"),
        &pinned,
    )
    .await
    .unwrap();
    check("daemon", &first, false, "/private#errors");
    check("daemon", &second, true, "/private#limits");
    assert!(wrong.is_empty(), "{wrong:#?}");
}
