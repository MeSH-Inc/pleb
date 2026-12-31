mod common;

#[cfg(unix)]
use common::write_executable;
use common::TempStateDir;

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::fetch::{fetch_document, FetchError, FetchOptions};
use pleb::policy::RenderMode;
use pleb::transport::cef::{
    clamp_disk_cache_size_bytes, expected_platform_sandbox, find_renderer_in,
    probe_renderer_binary, probe_renderer_capabilities, probe_renderer_in, CefProtocolError,
    CefRenderOptions, CefRenderer, CefSandboxError, CefStartupError, CefStartupFailureKind,
    CefTimeoutError, RendererCapabilities, RendererProbe, DEFAULT_DISK_CACHE_SIZE_BYTES,
    EXPECTED_LIFECYCLE_CAPABILITY, EXPECTED_POLICY_REVISION, EXPECTED_PROTOCOL,
    EXPECTED_SANDBOX_CAPABILITY, MAX_DISK_CACHE_SIZE_BYTES, MIN_DISK_CACHE_SIZE_BYTES,
};
use pleb::transport::{transport_error_kind, TransportError, TransportErrorKind};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn state_dir_with_cef() -> TempStateDir {
    let dir = TempStateDir::new();
    fs::create_dir(dir.path().join("cef")).unwrap();
    dir
}

#[cfg(unix)]
#[tokio::test]
async fn v4_meta_mock_renderer_handles_metadata_selectors_and_errors() {
    let state_dir = state_dir_with_cef();
    let custom_cache = state_dir.path().join("custom-cache");
    let renderer_bin = state_dir.path().join("cef").join("pleb-renderer");
    let log_file = state_dir.path().join("requests.log");

    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys

args_log = {log_path:?}
with open(args_log, "a") as f:
    f.write("ARGS=" + json.dumps(sys.argv[1:]) + "\n")

sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v2", "lifecycle_capability": "lifecycle-v2", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    with open(args_log, "a") as f:
        f.write("REQ=" + json.dumps(req) + "\n")

    url = req["url"]
    if url.endswith("/short"):
        html = "<html><head><title>Short</title></head><body><main><p>Tiny ok</p></main></body></html>".encode("utf-8")
        hdr = {{"status_code": 200, "final_url": "https://final.example/short-landed", "html_bytes": len(html), "error": None}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
        sys.stdout.buffer.write(html)
        sys.stdout.buffer.flush()
    elif url.endswith("/missing"):
        html = "<html><body><h1>Not Found</h1></body></html>".encode("utf-8")
        hdr = {{"status_code": 404, "final_url": "https://missing.example/404", "html_bytes": len(html), "error": None}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
        sys.stdout.buffer.write(html)
        sys.stdout.buffer.flush()
    elif url.endswith("/load-fail"):
        hdr = {{"status_code": 0, "final_url": url, "html_bytes": 0, "error": "load error -105", "error_kind": "load_error"}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
    elif url.endswith("/bad-selector"):
        hdr = {{"status_code": 200, "final_url": url, "html_bytes": 0, "error": "invalid selector: [unclosed", "error_kind": "invalid_selector"}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
    elif url.endswith("/timeout-kind"):
        hdr = {{"status_code": 0, "final_url": url, "html_bytes": 0, "error": "renderer budget exhausted", "error_kind": "timeout"}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
    else:
        html = "<html><body><p>Recovered after error</p></body></html>".encode("utf-8")
        hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
        sys.stdout.buffer.write(html)
        sys.stdout.buffer.flush()
"#,
        log_path = log_file.display().to_string(),
        platform = expected_platform_sandbox()
    );
    write_executable(&renderer_bin, &script);

    assert_eq!(
        probe_renderer_in(state_dir.path()),
        RendererProbe::Ready(renderer_bin.clone())
    );

    // Verify direct CefRenderer passes --cache-dir and preserves process across logical errors.
    let renderer = CefRenderer::new_direct(state_dir.path().to_path_buf(), None, false)
        .with_cache_dir(custom_cache.clone());
    let opts = CefRenderOptions {
        wait_for_selector: Some("[data-testid='tweet']".to_string()),
        ..Default::default()
    };

    let short = renderer
        .render("https://mock.example/short", &opts, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(short.status_code, 200);
    assert_eq!(short.final_url, "https://final.example/short-landed");
    assert!(short.html.contains("Tiny ok"));

    // Logical renderer error leaves the warm renderer process alive and preserves error_kind.
    let err = renderer
        .render(
            "https://mock.example/load-fail",
            &opts,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    let load_te = err
        .downcast_ref::<TransportError>()
        .expect("load error must carry structured TransportError");
    assert_eq!(load_te.kind, TransportErrorKind::LoadError);
    assert!(renderer.has_live_process());

    let sel_err = renderer
        .render(
            "https://mock.example/bad-selector",
            &opts,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    let sel_te = sel_err
        .downcast_ref::<TransportError>()
        .expect("invalid selector error must carry structured TransportError");
    assert_eq!(sel_te.kind, TransportErrorKind::InvalidSelector);
    assert!(renderer.has_live_process());

    // Timeout error_kind maps to CefTimeoutError regardless of message wording.
    let timeout_err = renderer
        .render(
            "https://mock.example/timeout-kind",
            &opts,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(
        timeout_err.is::<CefTimeoutError>(),
        "expected CefTimeoutError from error_kind=timeout, got: {timeout_err}"
    );
    assert!(renderer.has_live_process());

    let recovered = renderer
        .render("https://mock.example/ok", &opts, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(recovered.status_code, 200);
    assert!(recovered.html.contains("Recovered after error"));

    // Verify fetch_document propagates real 404 from CEF and does not blindly double-render <2KB pages.
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();

    let cef_opts = FetchOptions {
        render: RenderMode::Cef,
        wait_for_selector: Some("[data-testid='tweet']".to_string()),
        ..Default::default()
    };

    let doc = fetch_document(&ctx, "https://mock.example/short", &cef_opts)
        .await
        .unwrap();
    assert_eq!(doc.status_code, 200);
    assert_eq!(doc.final_url, "https://final.example/short-landed");

    let err_404 = fetch_document(&ctx, "https://mock.example/missing", &cef_opts)
        .await
        .unwrap_err();
    assert!(matches!(err_404, FetchError::HttpError { status: 404, .. }));
    assert_eq!(err_404.exit_code(), 3);
    // Explicit renders, even successful ones, must not train auto routing.
    let key = pleb::policy::SiteCache::key(&url::Url::parse("https://mock.example/short").unwrap());
    assert!(ctx.site_cache.get(&key).is_none());
    let err_404_fresh = fetch_document(&ctx, "https://missing-only.example/missing", &cef_opts)
        .await
        .unwrap_err();
    assert_eq!(err_404_fresh.exit_code(), 3);
    let missing = url::Url::parse("https://missing-only.example/missing").unwrap();
    assert!(ctx
        .site_cache
        .get(&pleb::policy::SiteCache::key(&missing))
        .is_none());

    // Even a pre-existing browser hint must yield to explicit negotiation
    // and to a previously learned clean Markdown mirror.
    use pleb::policy::page_cache::{now_unix_secs, AcceptClass, PageCacheKey, PageCacheStoreInput};
    for (source, class, strategy) in [
        (
            pleb::policy::SourceMode::Negotiate,
            AcceptClass::MarkdownNegotiate,
            "markdown_negotiated",
        ),
        (
            pleb::policy::SourceMode::Auto,
            AcceptClass::Html,
            "markdown_mirror",
        ),
    ] {
        let docs = url::Url::parse("https://mock.example/docs/reference").unwrap();
        ctx.site_cache
            .record(&pleb::policy::SiteCache::key(&docs), "cef");
        assert!(ctx
            .page_cache
            .store(
                ctx.page_cache.current_generation().unwrap(),
                None,
                &PageCacheKey::build(&docs, class).key_hex(),
                &PageCacheStoreInput {
                    request_url: docs.to_string(),
                    final_url: docs.to_string(),
                    extract_base_url: (strategy == "markdown_mirror").then(|| format!("{docs}.md")),
                    navigational_links: None,
                    status_code: 200,
                    content_type: Some("text/markdown".into()),
                    strategy: strategy.into(),
                    content_outcome: pleb::fetch::ContentOutcome::Complete,
                    body: b"# Reference\n\nPublic Markdown documentation.",
                },
                &pleb::transport::HttpCacheEvidence {
                    cache_evidence_complete: true,
                    ..Default::default()
                },
                now_unix_secs()
            )
            .unwrap());
        let response = fetch_document(
            &ctx,
            docs.as_str(),
            &FetchOptions {
                source,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(response.cached);
        assert_eq!(response.strategy, strategy);
    }

    let logged = fs::read_to_string(&log_file).unwrap();
    assert!(logged.contains(&format!("--cache-dir={}", custom_cache.display())));
    assert!(logged.contains(r#""wait_for_selector": "[data-testid='tweet']""#));
    // Short valid page (<2KB) was rendered once per fetch_document, not blindly retried twice.
    assert_eq!(logged.matches("https://mock.example/short").count(), 2);

    drop(renderer);
    drop(ctx);
}

#[cfg(unix)]
#[tokio::test]
async fn outdated_v3_renderer_fails_loudly_with_rebuild_hint() {
    let state_dir = state_dir_with_cef();
    let renderer_bin = state_dir.path().join("cef").join("pleb-renderer");
    write_executable(
        &renderer_bin,
        "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v3-cf-aware\nexit 1\n",
    );

    assert_eq!(
        probe_renderer_binary(&renderer_bin),
        RendererProbe::ProtocolMismatch {
            path: renderer_bin.clone(),
            found: Some("v3-cf-aware".to_string()),
            expected: EXPECTED_PROTOCOL,
        }
    );

    let renderer = CefRenderer::new_direct(state_dir.path().to_path_buf(), None, false);
    let err = renderer
        .render(
            "https://example.com",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>());
    let msg = err.to_string();
    assert!(msg.contains("v3-cf-aware"));
    assert!(msg.contains("v6-meta"));
    assert!(msg.contains("install-cef-"));
}

#[cfg(unix)]
#[tokio::test]
async fn mismatched_ready_banner_preserves_protocol_error_without_relaunch() {
    let state_dir = state_dir_with_cef();
    let renderer_bin = state_dir.path().join("cef/pleb-renderer");
    write_executable(
        &renderer_bin,
        r#"#!/bin/sh
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
echo launch >> "$PLEB_HOME/renderer-launches"
echo "renderer startup diagnostic" >&2
printf '%s\n' '{"ready":true,"protocol":"v3-cf-aware"}'
"#,
    );

    let renderer = CefRenderer::new_direct(state_dir.path().to_path_buf(), None, false);
    let url = "https://mock.example/banner-mismatch";
    let err = renderer
        .render(url, &CefRenderOptions::default(), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::ProtocolMismatch)
    );
    assert!(err.is::<CefProtocolError>());
    assert!(err.to_string().contains("v3-cf-aware"));

    let launches = state_dir.path().join("renderer-launches");
    assert_eq!(fs::read_to_string(&launches).unwrap(), "launch\n");
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        cef_renderer_executable: Some(renderer_bin),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();
    let options = FetchOptions {
        render: RenderMode::Cef,
        ..Default::default()
    };
    let err = fetch_document(&ctx, url, &options).await.unwrap_err();
    assert!(matches!(err, FetchError::CefUnavailable(detail) if detail.contains("v3-cf-aware")));
    assert_eq!(fs::read_to_string(&launches).unwrap(), "launch\nlaunch\n");
}

#[cfg(unix)]
#[test]
fn renderer_override_and_no_home_cef_isolation() {
    let empty_state = TempStateDir::new();
    if std::env::var("PLEB_NO_HOME_CEF").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        assert_eq!(find_renderer_in(empty_state.path()), None);
        assert_eq!(
            probe_renderer_in(empty_state.path()),
            RendererProbe::NotInstalled
        );
    }

    let custom_dir = TempStateDir::new();
    let custom_bin = custom_dir.path().join("custom-renderer");
    write_executable(
        &custom_bin,
        "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\nexit 0\n",
    );

    let renderer = CefRenderer::new_direct(empty_state.path().to_path_buf(), None, false)
        .with_renderer_executable(Some(custom_bin.clone()));
    assert_eq!(renderer.renderer_path(), Some(custom_bin.clone()));
    assert_eq!(renderer.probe(), RendererProbe::Ready(custom_bin));
}

#[test]
fn c_protocol_header_parses_escapes_surrogates_and_clamps_timeouts() {
    let c_harness = r#"
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <assert.h>
#include <stdio.h>
#include <string.h>
#define PLEB_WITH_LIFECYCLE 1
#include "protocol.h"

int main(void) {
    PlebRenderRequest req = {0};
    char err[256] = {0};

    // Surrogate pair (U+1F980 crab) + single quote + backslash in selector
    const char* line = "{\"url\":\"https://example.com/a?x=1&y=2\",\"wait_for_selector\":\"[data-x='a\\\\b'] \\uD83E\\uDD80\",\"timeout_ms\":12000}";
    int rc = pleb_parse_request_line(line, &req, err, sizeof(err));
    assert(rc == 0);
    assert(strcmp(req.url, "https://example.com/a?x=1&y=2") == 0);
    assert(req.timeout_ms == 12000);
    assert(strstr(req.wait_for_selector, "[data-x='a\\b']") != NULL);
    assert(strstr(req.wait_for_selector, "\xF0\x9F\xA6\x80") != NULL);

    char* js = pleb_build_poller_js(req.wait_for_selector, "MARK", "SERR", "META", "PRE", "none", 0, 5000, 5000);
    assert(js != NULL);
    assert(strstr(js, "\\'a\\\\b\\'") != NULL);
    assert(strstr(js, "try{el=document.querySelector(sel);}") != NULL);
    assert(strstr(js, "window.__plebPollerActive") != NULL);
    assert(strstr(js, "MutationObserver") != NULL);
    assert(strstr(js, "requestAnimationFrame") != NULL);
    assert(strstr(js, "hasEmptySpaRoot") != NULL);
    assert(strstr(js, "window.__plebInflight") != NULL);
    assert(strstr(js, "len>500") == NULL);
    free(js);
    pleb_render_request_free(&req);

    // Timeout clamping leaves headroom below caller deadline.
    int total = 0, post = 0, js_cap = 0;
    pleb_clamp_timeouts(5000, 1, 0, &total, &post, &js_cap);
    assert(total == 3500);
    assert(post == 3500);
    assert(js_cap == 3500);

    // Unpaired surrogate must fail loudly.
    assert(pleb_parse_request_line("{\"url\":\"https://x.com\",\"wait_for_selector\":\"\\uD800\"}", &req, err, sizeof(err)) != 0);

    // Exercise timezone helper and stdio line reader / ready+response writers.
    assert(pleb_build_timezone_js(NULL) == NULL);
    assert(pleb_build_timezone_js("") == NULL);
    char* tz_js = pleb_build_timezone_js("America/New_York");
    assert(tz_js != NULL && strstr(tz_js, "America/New_York") != NULL);
    free(tz_js);

    FILE* tmp = tmpfile();
    assert(tmp != NULL);
    PlebSandboxStatus sb = {0};
    sb.verified = 1;
    snprintf(sb.platform, sizeof(sb.platform), "macos_seatbelt");
    snprintf(sb.detail, sizeof(sb.detail), "file_probe=blocked(1)");
    pleb_write_ready_detailed(tmp, 1, &sb, NULL, NULL);
    pleb_write_response(tmp, 200, "https://example.com/a\"b", "<b>hi</b>", 9, NULL, 0, NULL, NULL);
    pleb_write_response(tmp, 0, "https://example.com/err", NULL, 0, NULL, 0, "load error -105", "load_error");
    fflush(tmp);
    assert(lseek(fileno(tmp), 0, SEEK_SET) == 0);

    PlebFdLineReader lr;
    pleb_fd_line_reader_init(&lr, fileno(tmp));
    char* rline = NULL;
    int too_long = 0;
    assert(pleb_read_line_interruptible(&lr, -1, &rline, PLEB_MAX_REQUEST_LINE_BYTES, &too_long) == 1);
    assert(too_long == 0 && strstr(rline, "\"ready\":true") != NULL);
    assert(strstr(rline, "\"sandbox_capability\":\"sandbox-v1\"") != NULL);
    assert(strstr(rline, "\"policy_revision\":\"egress-v2\"") != NULL);
    assert(strstr(rline, "\"lifecycle_capability\":\"lifecycle-v2\"") != NULL);
    assert(strstr(rline, "\"verified\":true") != NULL);
    assert(strstr(rline, "\"platform\":\"macos_seatbelt\"") != NULL);
    free(rline);

    assert(pleb_read_line_interruptible(&lr, -1, &rline, PLEB_MAX_REQUEST_LINE_BYTES, &too_long) == 1);
    assert(too_long == 0 && strstr(rline, "\"html_bytes\":9") != NULL && strstr(rline, "a\\\"b") != NULL);
    free(rline);

    // Consume the 9 raw HTML bytes from the buffered reader before reading the error response line.
    assert(lr.len - lr.pos >= 9);
    assert(memcmp(lr.buf + lr.pos, "<b>hi</b>", 9) == 0);
    lr.pos += 9;

    assert(pleb_read_line_interruptible(&lr, -1, &rline, PLEB_MAX_REQUEST_LINE_BYTES, &too_long) == 1);
    assert(too_long == 0 && strstr(rline, "\"error_kind\":\"load_error\"") != NULL);
    free(rline);
    fclose(tmp);

    return 0;
}
"#;
    let dir = TempStateDir::new();
    let src = dir.path().join("test_proto.c");
    let bin = dir.path().join("test_proto");
    fs::write(&src, c_harness).unwrap();

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cef_inc = manifest_dir.join("cef");
    generate_script_headers(dir.path());
    let status = std::process::Command::new("cc")
        .arg("-std=c99")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-pthread")
        .arg("-I")
        .arg(dir.path())
        .arg("-I")
        .arg(cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("cc compiler must be available");
    assert!(status.success(), "C protocol harness failed to compile");

    let run = std::process::Command::new(&bin)
        .status()
        .expect("failed to execute C protocol harness");
    assert!(run.success(), "C protocol harness assertions failed");
}

#[test]
fn adversarial_explicit_missing_renderer_override_does_not_fallback_to_state_dir() {
    let dir = TempStateDir::new();
    let cef_dir = dir.path().join("cef");
    fs::create_dir_all(&cef_dir).unwrap();
    let state_renderer = cef_dir.join("pleb-renderer");
    fs::write(
        &state_renderer,
        b"#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
    )
    .unwrap();

    // Nonexistent explicit override must NOT silently fall back to state_dir/cef/pleb-renderer.
    let missing = dir.path().join("does-not-exist-renderer");
    assert!(
        pleb::transport::cef::find_renderer_with_override(dir.path(), Some(&missing)).is_none(),
        "explicit missing renderer override must not fall back to state_dir"
    );
    assert!(matches!(
        pleb::transport::cef::probe_renderer_with_override(dir.path(), Some(&missing)),
        RendererProbe::NotInstalled
    ));

    // Empty path override falls through cleanly to state_dir/cef/pleb-renderer.
    assert_eq!(
        pleb::transport::cef::find_renderer_with_override(
            dir.path(),
            Some(std::path::Path::new(""))
        ),
        Some(state_renderer)
    );
}

#[test]
fn v5_poller_js_short_page_settles_fast_and_waits_for_empty_spa_root() {
    let Some(node_bin) = find_working_node() else {
        return;
    };

    let c_emitter = r#"
#include <stdio.h>
#include <stdlib.h>
#include "protocol.h"

int main(void) {
    char* js = pleb_build_poller_js(NULL, "MARK:", "SERR:", "META:", "PRE:", "none", 0, 4000, 4000);
    if (!js) return 1;
    fputs(js, stdout);
    free(js);
    return 0;
}
"#;
    let dir = TempStateDir::new();
    let src = dir.path().join("emit_poller.c");
    let bin = dir.path().join("emit_poller");
    fs::write(&src, c_emitter).unwrap();

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cef_inc = manifest_dir.join("cef");
    generate_script_headers(dir.path());
    let compile = std::process::Command::new("cc")
        .arg("-std=c99")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Wno-unused-function")
        .arg("-Werror")
        .arg("-I")
        .arg(dir.path())
        .arg("-I")
        .arg(cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("cc compiler must be available");
    assert!(compile.success());

    let emitted = std::process::Command::new(&bin)
        .output()
        .expect("failed to execute poller emitter");
    assert!(emitted.status.success());
    let poller_js = String::from_utf8(emitted.stdout).unwrap();

    let node_harness = format!(
        r#"
const vm = require('vm');
const pollerCode = {poller_json};

function runScenario(setupFn) {{
    return new Promise((resolve, reject) => {{
        const logs = [];
        const started = Date.now();
        const sandbox = {{
            window: {{}},
            document: {{
                body: {{ innerText: '' }},
                documentElement: {{ outerHTML: '<html></html>' }},
                scripts: [],
                querySelector: () => null,
            }},
            MutationObserver: class {{
                constructor(cb) {{ this.cb = cb; }}
                observe() {{}}
                disconnect() {{}}
            }},
            requestAnimationFrame: (fn) => setTimeout(fn, 10),
            setInterval,
            clearInterval,
            setTimeout,
            Date,
            console: {{
                log: (msg) => {{
                    logs.push({{ msg: String(msg), elapsed: Date.now() - started }});
                }},
            }},
        }};
        setupFn(sandbox, () => logs);
        vm.runInNewContext(pollerCode, sandbox);
        const wait = setInterval(() => {{
            if (logs.length > 0) {{
                clearInterval(wait);
                setTimeout(() => resolve({{ logs, elapsed: logs[0].elapsed }}), 60);
            }} else if (Date.now() - started > 3000) {{
                clearInterval(wait);
                reject(new Error('poller timed out'));
            }}
        }}, 20);
    }});
}}

(async () => {{
    // 1. Short static page (<= 500 chars) must settle quickly (< 350ms, well below 1500ms floor).
    const shortRes = await runScenario((sb) => {{
        sb.document.body.innerText = 'Hello short page';
        sb.document.documentElement.outerHTML = '<html><body><p>Hello short page</p></body></html>';
        sb.window.__plebInflight = 0;
    }});
    if (shortRes.logs.length !== 1 || shortRes.elapsed >= 350) {{
        throw new Error('short page failed fast settle: ' + JSON.stringify(shortRes));
    }}

    // 2. Empty SPA root (#root with < 50 chars) must wait until hydrated before settling.
    const spaRes = await runScenario((sb) => {{
        const rootEl = {{ innerText: '' }};
        sb.document.body.innerText = '';
        sb.document.documentElement.outerHTML = '<html><body><div id="root"></div></body></html>';
        sb.document.querySelector = (s) => s.includes('#root') ? rootEl : null;
        sb.window.__plebInflight = 0;
        setTimeout(() => {{
            rootEl.innerText = 'Hydrated SPA article content with more than fifty characters of prose.';
            sb.document.body.innerText = rootEl.innerText;
            sb.document.documentElement.outerHTML = '<html><body><div id="root"><p>Hydrated</p></div></body></html>';
        }}, 160);
    }});
    if (spaRes.logs.length !== 1 || spaRes.elapsed < 300 || !spaRes.logs[0].msg.includes('Hydrated')) {{
        throw new Error('empty SPA root failed hydration wait: ' + JSON.stringify(spaRes));
    }}

    // 3. Active inflight subresources block settle until __plebInflight reaches 0.
    const inflightRes = await runScenario((sb) => {{
        sb.document.body.innerText = 'Ready text';
        sb.document.documentElement.outerHTML = '<html><body>Ready text</body></html>';
        sb.window.__plebInflight = 2;
        setTimeout(() => {{ sb.window.__plebInflight = 0; }}, 160);
    }});
    if (inflightRes.logs.length !== 1 || inflightRes.elapsed < 300) {{
        throw new Error('inflight subresources did not gate settle: ' + JSON.stringify(inflightRes));
    }}

    // 4. Active bot challenge interstitial dumps immediately instead of waiting out a challenge timer.
    const challengeRes = await runScenario((sb) => {{
        sb.document.body.innerText = 'Just a moment... Checking your browser before accessing';
        sb.document.documentElement.outerHTML = '<html><body>Checking your browser</body></html>';
        sb.window.__plebInflight = 1;
    }});
    if (challengeRes.logs.length !== 1 || challengeRes.elapsed >= 200) {{
        throw new Error('challenge interstitial did not fail fast: ' + JSON.stringify(challengeRes));
    }}
}})().catch((err) => {{
    console.error(err);
    process.exit(1);
}});
"#,
        poller_json = serde_json::to_string(&poller_js).unwrap()
    );

    let script_path = dir.path().join("verify_poller.js");
    fs::write(&script_path, node_harness).unwrap();
    let out = std::process::Command::new(&node_bin)
        .arg(&script_path)
        .output()
        .expect("failed to run node poller harness");
    assert!(
        out.status.success(),
        "poller JS behavioral harness failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn extract_quoted_assignment(src: &str, key: &str) -> String {
    let prefix = format!("{key}=\"");
    src.lines()
        .find_map(|line| {
            let rest = line.trim().strip_prefix(&prefix)?;
            let end = rest.find('"')?;
            Some(rest[..end].to_string())
        })
        .unwrap_or_else(|| panic!("missing {key}=\"...\" assignment"))
}

#[test]
fn chromium_cronet_cef_version_and_keyring_parity() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let transport_src = fs::read_to_string(root.join("src/transport/mod.rs")).unwrap();
    let chrome_major: u32 = transport_src
        .lines()
        .find_map(|line| {
            let rest = line.trim().strip_prefix("const CHROME_MAJOR: usize = ")?;
            rest.strip_suffix(';')?.trim().parse().ok()
        })
        .expect("missing CHROME_MAJOR in src/transport/mod.rs");
    let chrome_full = transport_src
        .lines()
        .find_map(|line| {
            let rest = line.trim().strip_prefix("const CHROME_FULL: &str = \"")?;
            let end = rest.find('"')?;
            Some(rest[..end].to_string())
        })
        .expect("missing CHROME_FULL in src/transport/mod.rs");
    assert!(
        chrome_full.starts_with(&format!("{chrome_major}.0.")),
        "CHROME_FULL ({chrome_full}) must start with {chrome_major}.0."
    );

    let cronet_mac = fs::read_to_string(root.join("scripts/download-cronet-macos.sh")).unwrap();
    let cronet_linux = fs::read_to_string(root.join("scripts/download-cronet-linux.sh")).unwrap();
    let mac_commit = extract_quoted_assignment(&cronet_mac, "COMMIT");
    let linux_commit = extract_quoted_assignment(&cronet_linux, "COMMIT");
    assert_eq!(
        mac_commit, linux_commit,
        "macOS and Linux Cronet scripts must pin the same SagerNet/cronet-go commit"
    );
    assert!(
        cronet_mac.contains(&chrome_full) && cronet_linux.contains(&chrome_full),
        "Cronet download scripts must stay aligned with CHROME_FULL ({chrome_full})"
    );

    let cef_mac = fs::read_to_string(root.join("scripts/install-cef-mac.sh")).unwrap();
    let cef_linux = fs::read_to_string(root.join("scripts/install-cef-linux.sh")).unwrap();
    let cef_helpers = fs::read_to_string(root.join("cef/setup-helpers.sh")).unwrap();
    let mac_cef_ver = extract_quoted_assignment(&cef_mac, "CEF_VERSION");
    let linux_cef_ver = extract_quoted_assignment(&cef_linux, "CEF_VERSION");
    assert_eq!(
        mac_cef_ver, linux_cef_ver,
        "macOS and Linux CEF installers must pin the same CEF_VERSION"
    );
    assert!(
        mac_cef_ver.contains(&format!("+chromium-{chrome_major}.0.")),
        "CEF_VERSION ({mac_cef_ver}) must match CHROME_MAJOR ({chrome_major})"
    );

    let expected_api = (chrome_major * 100).to_string();
    assert_eq!(
        extract_quoted_assignment(&cef_mac, "CEF_API_VERSION"),
        expected_api
    );
    assert_eq!(
        extract_quoted_assignment(&cef_linux, "CEF_API_VERSION"),
        expected_api
    );
    assert!(
        cef_linux.contains("CEF_PLATFORM=\"linux64\"")
            && cef_linux.contains("CEF_PLATFORM=\"linuxarm64\""),
        "scripts/install-cef-linux.sh must support both linux64 (x86_64) and linuxarm64 (aarch64)"
    );
    assert!(
        cef_helpers.contains(&format!("CEF_API_VERSION=\"${{3:-{expected_api}}}\"")),
        "cef/setup-helpers.sh default CEF_API_VERSION must equal {expected_api}"
    );

    let renderer_mac = fs::read_to_string(root.join("cef/renderer.m")).unwrap();
    let renderer_linux = fs::read_to_string(root.join("cef/renderer_linux.c")).unwrap();
    let renderer_core = fs::read_to_string(root.join("cef/renderer_core.h")).unwrap();
    let ssrf_h = fs::read_to_string(root.join("cef/ssrf.h")).unwrap();
    let helper_core = fs::read_to_string(root.join("cef/helper_core.h")).unwrap();
    assert!(
        !ssrf_h.contains("include/capi/") && !ssrf_h.contains("cef_"),
        "cef/ssrf.h must remain a pure zero-CEF-SDK header"
    );
    assert!(
        renderer_mac.contains("--use-mock-keychain")
            && renderer_mac.contains("--password-store=basic")
            && renderer_mac.contains("--disk-cache-size=")
            && renderer_mac.contains("pleb_close_inherited_fds")
            && renderer_mac.contains("pleb_start_parent_watcher")
            && renderer_mac.contains("cef_initialize(&main_args, &settings, &g_app, NULL)"),
        "cef/renderer.m must pass --use-mock-keychain, --password-store=basic, --disk-cache-size=, startup FD hygiene, parent watcher, and &g_app"
    );
    assert!(
        renderer_linux.contains("--password-store=basic")
            && renderer_linux.contains("--disk-cache-size=")
            && renderer_linux.contains("pleb_close_inherited_fds")
            && renderer_linux.contains("pleb_start_parent_watcher")
            && renderer_linux.contains("cef_initialize(&main_args, &settings, &g_app, NULL)"),
        "cef/renderer_linux.c must pass --password-store=basic, --disk-cache-size=, startup FD hygiene, parent watcher, and &g_app"
    );
    assert!(
        renderer_core.contains("#include \"ssrf.h\"")
            && renderer_core.contains("pleb_close_browser_and_shutdown")
            && renderer_core.contains("pleb_parent_is_dead")
            && renderer_core.contains("on_before_command_line_processing")
            && renderer_core.contains("on_before_child_process_launch")
            && renderer_core.contains("on_context_initialized")
            && renderer_core.contains("component_updates.component_updates_enabled")
            && renderer_core.contains("net.network_prediction_options")
            && renderer_core.contains("use-mock-keychain")
            && renderer_core.contains("password-store")
            && renderer_core.contains("disable-component-update")
            && renderer_core.contains("disable-background-networking")
            && renderer_core.contains("component-updater")
            && renderer_core.contains("gaia-url")
            && renderer_core.contains("disk-cache-size")
            && renderer_core.contains("NetworkTimeServiceQuerying")
            && renderer_core.contains("PreconnectToSearch")
            && renderer_core.contains("pleb_merge_csv_switch"),
        "cef/renderer_core.h must enforce ssrf.h include, native lifecycle shutdown, keyring isolation, zero-egress suppression, verified pref names, feature merging, and disk cache cap"
    );
    assert!(
        cef_mac.contains("PLEB_RENDERER_POLICY=")
            && cef_linux.contains("PLEB_RENDERER_POLICY=")
            && cef_mac.contains("PLEB_RENDERER_LIFECYCLE=")
            && cef_linux.contains("PLEB_RENDERER_LIFECYCLE="),
        "macOS and Linux CEF installers must enforce PLEB_RENDERER_POLICY and PLEB_RENDERER_LIFECYCLE marker parity"
    );
    assert!(
        helper_core.contains("on_before_command_line_processing")
            && helper_core.contains("use-mock-keychain")
            && helper_core.contains("password-store"),
        "cef/helper_core.h must enforce keyring isolation in CEF helper subprocesses"
    );
    assert!(
        renderer_linux.contains("display_env[0] != '\\0'"),
        "cef/renderer_linux.c must treat empty DISPLAY=\"\" as headless (Ozone headless)"
    );
    let cef_rs = fs::read_to_string(root.join("src/transport/cef.rs")).unwrap();
    assert!(
        !cef_rs.contains("Command::new(\"Xvfb\")")
            && !cef_rs.contains("cmd.env(\"DISPLAY\", \":99\")"),
        "src/transport/cef.rs must not unconditionally inject DISPLAY=:99 / Xvfb and break Ozone headless"
    );

    // Cross-verify data/native-deps.json against every Cronet & CEF installer script
    // and enforce SHA-256 (zero SHA-1 remnants) across all native dependency downloads.
    let manifest_raw = fs::read_to_string(root.join("data/native-deps.json"))
        .expect("missing data/native-deps.json manifest");
    let manifest: serde_json::Value =
        serde_json::from_str(&manifest_raw).expect("data/native-deps.json must be valid JSON");
    assert_eq!(manifest["schema_version"], 1);

    let cronet = &manifest["cronet"];
    assert_eq!(cronet["chromium_major"], chrome_major as u64);
    assert_eq!(cronet["chromium_version"], chrome_full);
    assert_eq!(cronet["upstream_commit"], mac_commit);
    let mirror_base = cronet["mirror_base_url"]
        .as_str()
        .expect("cronet.mirror_base_url string");
    assert!(
        cronet_mac.contains(mirror_base) && cronet_linux.contains(mirror_base),
        "Cronet download scripts must reference mirror_base_url ({mirror_base}) from data/native-deps.json"
    );
    let mac_cronet_sha = cronet["artifacts"]["darwin_arm64"]["sha256"]
        .as_str()
        .unwrap();
    let linux_amd64_sha = cronet["artifacts"]["linux_amd64"]["sha256"]
        .as_str()
        .unwrap();
    let linux_arm64_sha = cronet["artifacts"]["linux_arm64"]["sha256"]
        .as_str()
        .unwrap();
    assert_eq!(mac_cronet_sha.len(), 64);
    assert_eq!(linux_amd64_sha.len(), 64);
    assert_eq!(linux_arm64_sha.len(), 64);
    assert!(cronet_mac.contains(mac_cronet_sha));
    assert!(cronet_linux.contains(linux_amd64_sha));
    assert!(cronet_linux.contains(linux_arm64_sha));

    let cef = &manifest["cef"];
    assert_eq!(cef["chromium_major"], chrome_major as u64);
    assert_eq!(cef["cef_version"], mac_cef_ver);
    assert_eq!(cef["cef_api_version"], expected_api);
    let mac_cef_sha = cef["artifacts"]["macosarm64"]["sha256"].as_str().unwrap();
    let linux64_cef_sha = cef["artifacts"]["linux64"]["sha256"].as_str().unwrap();
    let linuxarm64_cef_sha = cef["artifacts"]["linuxarm64"]["sha256"].as_str().unwrap();
    assert_eq!(mac_cef_sha.len(), 64);
    assert_eq!(linux64_cef_sha.len(), 64);
    assert_eq!(linuxarm64_cef_sha.len(), 64);
    assert!(cef_mac.contains(mac_cef_sha));
    assert!(cef_linux.contains(linux64_cef_sha));
    assert!(cef_linux.contains(linuxarm64_cef_sha));

    for (name, script) in [
        ("scripts/install-cef-mac.sh", &cef_mac),
        ("scripts/install-cef-linux.sh", &cef_linux),
    ] {
        assert!(
            !script.contains("CEF_SHA1")
                && !script.contains("sha1sum")
                && !script.contains("shasum -a 1"),
            "{name} must use SHA-256 verification with zero SHA-1 remnants"
        );
    }
}

#[cfg(unix)]
fn require_live_cef_renderer_path() -> PathBuf {
    let no_home_cef =
        std::env::var("PLEB_NO_HOME_CEF").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let renderer_path = std::env::var_os("PLEB_CEF_RENDERER")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if no_home_cef {
                return None;
            }
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            find_renderer_in(&home.join(".pleb"))
        })
        .expect(
            "staged live CEF renderer not found; set PLEB_CEF_RENDERER (e.g. via `bash scripts/install-cef-mac.sh --force --prefix /tmp/pleb-cef-test`)",
        );
    assert!(
        renderer_path.is_file(),
        "PLEB_CEF_RENDERER does not exist at {}",
        renderer_path.display()
    );
    assert_eq!(
        probe_renderer_binary(&renderer_path),
        RendererProbe::Ready(renderer_path.clone()),
        "staged renderer at {} must match {EXPECTED_PROTOCOL}/{EXPECTED_SANDBOX_CAPABILITY}/{EXPECTED_POLICY_REVISION}",
        renderer_path.display()
    );
    let caps = probe_renderer_capabilities(&renderer_path)
        .expect("staged renderer binary must be readable for capability inspection");
    assert!(
        caps.supports_lifecycle_and_cache_budget(),
        "staged renderer at {} lacks {EXPECTED_LIFECYCLE_CAPABILITY} (found {:?}); rebuild with --force",
        renderer_path.display(),
        caps
    );
    renderer_path
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires staged v6-meta/lifecycle-v2 CEF renderer; run explicitly via --ignored"]
async fn live_cef_renderer_cold_start_static_and_spa_hydration() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let renderer_path = require_live_cef_renderer_path();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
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
                let body: &[u8] = match path {
                    "/static" => b"<!DOCTYPE html><html><head><title>Local Static</title></head><body><main><h1>Local Static</h1><p>Static CEF render verified.</p></main></body></html>",
                    "/spa" => b"<!DOCTYPE html><html><head><title>Local SPA</title></head><body><div id=\"root\"></div><script>setTimeout(function(){document.getElementById('root').innerHTML='<main><article data-ready=\"1\"><h1>Hydrated SPA</h1><p>Client-rendered content loaded asynchronously via script for verification.</p></article></main>';},150);</script></body></html>",
                    _ => b"<!DOCTYPE html><html><body>not found</body></html>",
                };
                let status = if matches!(path, "/static" | "/spa") {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    // Allocate under /tmp to also exercise macOS /tmp -> /private/tmp cache path canonicalization.
    let state_dir = TempStateDir::new();
    let cache_dir = state_dir.path().join("cef-cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let renderer = CefRenderer::new_direct(state_dir.path().to_path_buf(), None, false)
        .with_cache_dir(cache_dir)
        .with_renderer_executable(Some(renderer_path))
        .with_disk_cache_size_bytes(32 * 1024 * 1024)
        .with_require_lifecycle_capability(true);

    let static_url = format!("http://{addr}/static");
    let static_res = renderer
        .render(
            &static_url,
            &CefRenderOptions::default(),
            Duration::from_secs(15),
        )
        .await
        .expect("cold-start static CEF render should succeed without keyring deadlock");
    assert_eq!(static_res.status_code, 200);
    assert!(static_res.html.contains("Static CEF render verified."));

    let spa_url = format!("http://{addr}/spa");
    let spa_res = renderer
        .render(
            &spa_url,
            &CefRenderOptions {
                wait_for_selector: Some("article[data-ready=\"1\"]".to_string()),
                ..Default::default()
            },
            Duration::from_secs(15),
        )
        .await
        .expect("JS-hydrated SPA render with selector wait should succeed");
    assert_eq!(spa_res.status_code, 200);
    assert!(spa_res
        .html
        .contains("Client-rendered content loaded asynchronously"));

    drop(renderer);
    server.abort();
}

#[test]
fn v6_meta_c_protocol_parses_reveal_scroll_and_writes_meta_bytes() {
    let c_harness = r#"
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include "protocol.h"

int main(void) {
    assert(strcmp(PLEB_RENDERER_PROTOCOL_VERSION, "v6-meta") == 0);

    PlebRenderRequest req = {0};
    char err[256] = {0};
    assert(pleb_parse_request_line(
        "{\"url\":\"https://example.com\",\"reveal\":\"disclosures\",\"scroll\":12,\"timeout_ms\":5000}",
        &req, err, sizeof(err)) == 0);
    assert(strcmp(req.reveal, "disclosures") == 0);
    assert(req.scroll == 12);
    pleb_render_request_free(&req);

    // Invalid reveal value rejected.
    assert(pleb_parse_request_line(
        "{\"url\":\"https://example.com\",\"reveal\":\"bogus\"}",
        &req, err, sizeof(err)) != 0);
    // Scroll out of 0..=20 range rejected.
    assert(pleb_parse_request_line(
        "{\"url\":\"https://example.com\",\"scroll\":21}",
        &req, err, sizeof(err)) != 0);
    assert(pleb_parse_request_line(
        "{\"url\":\"https://example.com\",\"scroll\":-1}",
        &req, err, sizeof(err)) != 0);

    // Meta payload serialization writes both html_bytes and meta_bytes.
    FILE* tmp = tmpfile();
    assert(tmp != NULL);
    const char* html = "<html>ok</html>";
    const char* meta = "{\"scroll_steps_performed\":2}";
    pleb_write_response(tmp, 200, "https://example.com", html, strlen(html), meta, strlen(meta), NULL, NULL);
    rewind(tmp);
    char hdr[512] = {0};
    assert(fgets(hdr, sizeof(hdr), tmp) != NULL);
    assert(strstr(hdr, "\"html_bytes\":15") != NULL);
    assert(strstr(hdr, "\"meta_bytes\":28") != NULL);
    char payload[128] = {0};
    size_t n = fread(payload, 1, strlen(html) + strlen(meta), tmp);
    assert(n == strlen(html) + strlen(meta));
    assert(memcmp(payload, html, strlen(html)) == 0);
    assert(memcmp(payload + strlen(html), meta, strlen(meta)) == 0);
    fclose(tmp);
    return 0;
}
"#;
    let dir = TempStateDir::new();
    let src = dir.path().join("test_v6_meta.c");
    let bin = dir.path().join("test_v6_meta");
    fs::write(&src, c_harness).unwrap();
    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    generate_script_headers(dir.path());
    let compile = std::process::Command::new("cc")
        .arg("-std=c99")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Wno-unused-function")
        .arg("-Werror")
        .arg("-I")
        .arg(dir.path())
        .arg("-I")
        .arg(cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("cc compiler must be available");
    assert!(
        compile.status.success(),
        "C compile failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let run = std::process::Command::new(&bin).output().unwrap();
    assert!(
        run.status.success(),
        "C harness failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
}

const PAGE_SCRIPTS: [&str; 2] = ["reveal_script", "shadow_dom"];

fn generate_script_headers(directory: &Path) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for name in PAGE_SCRIPTS {
        let status = std::process::Command::new("python3")
            .arg(root.join("scripts/generate-reveal-header.py"))
            .arg(root.join(format!("cef/{name}.js")))
            .arg(directory.join(format!("{name}.h")))
            .status()
            .expect("Python 3 must be available");
        assert!(status.success(), "no header for {name}.js");
    }
}

#[test]
fn page_scripts_and_their_headers_stay_in_exact_parity() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = TempStateDir::new();
    generate_script_headers(dir.path());
    for name in PAGE_SCRIPTS {
        let raw_js = fs::read_to_string(root.join(format!("cef/{name}.js"))).unwrap();
        let header = fs::read_to_string(dir.path().join(format!("{name}.h"))).unwrap();
        let start = format!(
            "#pragma once\n\nstatic const char PLEB_{}_JS[] =\n",
            name.to_uppercase()
        );
        let literals = header
            .strip_prefix(&start)
            .and_then(|array| array.strip_suffix(";\n"))
            .expect("generated C array");
        let reconstructed: String = literals
            .lines()
            .map(|line| serde_json::from_str::<String>(line).expect("valid JSON string literal"))
            .collect();
        assert_eq!(
            reconstructed, raw_js,
            "generated header must match cef/{name}.js byte-for-byte"
        );
    }
}

fn find_working_node() -> Option<PathBuf> {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Some(PathBuf::from("node"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let nvm_dir = PathBuf::from(home).join(".nvm/versions/node");
        if let Ok(entries) = fs::read_dir(nvm_dir) {
            let mut candidates: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin/node"))
                .filter(|p| p.is_file())
                .collect();
            candidates.sort();
            candidates.reverse();
            for cand in candidates {
                if std::process::Command::new(&cand)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success())
                {
                    return Some(cand);
                }
            }
        }
    }
    None
}

#[test]
fn node_vm_harness_verifies_reveal_scroll_security_and_nav_guards() {
    let Some(node_bin) = find_working_node() else {
        return;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script_js = fs::read_to_string(root.join("cef/reveal_script.js")).unwrap();
    let dir = TempStateDir::new();
    let test_js = r#"
const vm = require('vm');
const revealSrc = __SCRIPT_JSON__;

function runReveal(setupFn, cfg) {
    const sandbox = vm.createContext({
        Date, Math, Number, String, Array, JSON, Promise, Set, TextEncoder,
        setTimeout, clearTimeout,
        requestAnimationFrame: (cb) => setTimeout(cb, 5),
        MutationObserver: class { observe() {} disconnect() {} },
        window: { __plebInflight: 0, scrollY: 0, innerHeight: 800, scrollTo: (_x, y) => { sandbox.window.scrollY = y; } },
        location: { origin: 'https://app.example.com', pathname: '/docs' },
        document: {
            body: { innerText: '' },
            documentElement: { scrollHeight: 800, clientHeight: 800, scrollTop: 0 },
            scrollingElement: { scrollHeight: 800, clientHeight: 800, scrollTop: 0 },
            querySelector: () => null,
            querySelectorAll: () => [],
            getElementById: () => null,
        },
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', overflowY: 'visible', height: '40px' }),
    });
    setupFn(sandbox);
    vm.runInContext(revealSrc, sandbox);
    return sandbox.__plebRevealAndScroll(cfg);
}

(async () => {
    // 1. Challenge gate aborts with zero clicks/scrolls.
    let challengeClicks = 0;
    const chRes = await runReveal((sb) => {
        sb.document.body.innerText = 'Checking your browser before accessing...';
        sb.document.querySelectorAll = (sel) => sel.includes('tab') ? [{ click: () => { challengeClicks++; } }] : [];
    }, { mode: 'all', scrollSteps: 3, budgetMs: 2000 });
    if (!chRes.challenge_detected || challengeClicks !== 0 || chRes.scroll_steps_performed !== 0) {
        throw new Error('challenge case failed: ' + JSON.stringify(chRes));
    }

    // 2. Destructive label & omitted-type <button> inside <form> are skipped, while safe tab & disclosure open.
    const clicked = [];
    const mkBtn = (label, attrs, closestFn, clickFn) => {
        const obj = {
            nodeType: 1,
            tagName: 'BUTTON',
            attrs: Object.assign({}, attrs),
            childNodes: [{ nodeType: 3, nodeValue: label }],
            getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; },
            hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) && this.attrs[k] !== undefined; },
            closest(sel) { return closestFn(sel, obj); },
            getBoundingClientRect() { return { width: 80, height: 24 }; },
            click() { clickFn(obj); },
        };
        return obj;
    };
    const pPy = {
        nodeType: 1, tagName: 'DIV', id: 'p-py',
        outerHTML: '<div><p>pip install sdk</p></div>', textContent: 'pip install sdk',
        attrs: {},
        getAttribute(k) { return this.attrs[k] ?? null; },
        hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) && this.attrs[k] !== undefined; },
        getBoundingClientRect() { return { width: 400, height: 100 }; },
    };
    const pGo = {
        nodeType: 1, tagName: 'DIV', id: 'p-go',
        outerHTML: '<div><p>go get sdk</p></div>', textContent: 'go get sdk',
        attrs: {},
        getAttribute(k) { return this.attrs[k] ?? null; },
        hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) && this.attrs[k] !== undefined; },
        getBoundingClientRect() { return { width: 400, height: 100 }; },
    };
    let activePanel = 'py';
    let activeTab, safeTab;
    activeTab = mkBtn('Python', { role: 'tab', 'aria-selected': 'true', 'aria-controls': 'p-py' },
        (sel, self) => (sel === 'main' ? self : null),
        () => { clicked.push('restore-Python'); activePanel = 'py'; activeTab.attrs['aria-selected'] = 'true'; safeTab.attrs['aria-selected'] = 'false'; });
    safeTab = mkBtn('Go', { role: 'tab', 'aria-selected': 'false', 'aria-controls': 'p-go' },
        (sel, self) => (sel === 'main' ? self : null),
        () => { clicked.push('Go'); activePanel = 'go'; activeTab.attrs['aria-selected'] = 'false'; safeTab.attrs['aria-selected'] = 'true'; });
    const formSubmitBtn = mkBtn('More', { 'aria-expanded': 'false' },
        (sel, self) => ((sel === 'form' || sel === 'main') ? self : null),
        () => { clicked.push('FORM_SUBMIT_SHOULD_NOT_RUN'); });
    const deleteBtn = mkBtn('Delete Account', { 'aria-expanded': 'false', type: 'button' },
        (sel, self) => (sel === 'main' ? self : null),
        () => { clicked.push('DELETE_SHOULD_NOT_RUN'); });
    const tablistEl = {
        nodeType: 1,
        querySelectorAll: () => [activeTab, safeTab],
        closest: () => null,
        getAttribute: () => null,
        hasAttribute: () => false,
        getBoundingClientRect: () => ({ width: 300, height: 40 }),
    };
    const res = await runReveal((sb) => {
        sb.document.querySelectorAll = (sel) => {
            if (sel.includes('main')) return [{ nodeType: 1, contains: () => true, getBoundingClientRect: () => ({ width: 800, height: 900 }) }];
            if (sel === '[role="tablist"]') return [tablistEl];
            if (sel === '[aria-expanded="false"]') return [formSubmitBtn, deleteBtn];
            if (sel === '[id="p-py"]') return activePanel === 'py' ? [pPy] : [];
            if (sel === '[id="p-go"]') return activePanel === 'go' ? [pGo] : [];
            return [];
        };
        sb.document.getElementById = (id) => {
            if (id === 'p-py' && activePanel === 'py') return pPy;
            if (id === 'p-go' && activePanel === 'go') return pGo;
            return null;
        };
    }, { mode: 'all', scrollSteps: 0, budgetMs: 3000 });
    if (clicked.includes('FORM_SUBMIT_SHOULD_NOT_RUN') || clicked.includes('DELETE_SHOULD_NOT_RUN')) {
        throw new Error('unsafe control clicked: ' + JSON.stringify(clicked));
    }
    if (res.revealed_panels.length < 2 || !res.revealed_panels.some(p => p.label === 'Go')) {
        throw new Error('tab panels not captured: ' + JSON.stringify(res));
    }

    const disclosureClicks = [];
    function neighborCase(label, role, text, wrapper = 'DIV', both = false) {
        const btn = mkBtn(label, {role, 'aria-expanded':'false'}, () => null, () => disclosureClicks.push(label));
        const panel = {nodeType:1, tagName:'DIV', textContent:text, childNodes:[{nodeType:3,nodeValue:text}],
            hasAttribute:k => k === 'hidden', getAttribute:() => null};
        btn.parentElement = {nodeType:1, tagName:wrapper, childNodes:[btn,panel], getAttribute:() => null, hasAttribute:() => false};
        btn.nextElementSibling = panel;
        if (both) btn.previousElementSibling = panel;
        return btn;
    }
    const substantial = 'Refunds are allowed within thirty days of purchase.';
    const controls = [
        neighborCase('Widget', ' combobox ', 'short'),
        neighborCase('Tab', ' tab ', 'short'),
        neighborCase('Static', '', substantial),
        neighborCase('Unicode', '', 'é'.repeat(16)),
        neighborCase('Whitespace', '', 'Some detailed information is here.'),
        neighborCase('Ambiguous', '', substantial, 'DIV', true),
        neighborCase('Wrapper', '', substantial, 'P'),
    ];
    await runReveal(sb => {
        sb.document.querySelectorAll = sel => sel.includes('main') ? [{contains:() => true}]
            : sel === '[aria-expanded="false"]' ? controls : [];
    }, {mode:'disclosures',scrollSteps:0,budgetMs:4000});
    if (disclosureClicks.join(',') !== 'Whitespace,Ambiguous,Wrapper') {
        throw new Error('disclosure eligibility: ' + JSON.stringify(disclosureClicks));
    }

    // 3. Multi-tablist synchronized container scoping (Docusaurus pattern): each tablist resolves its own tightest container, not the whole article.
    let syncVal = 'npm';
    const makeSyncGroup = (npmCmd, yarnCmd) => {
        const panel = {
            nodeType: 1, tagName: 'DIV',
            get outerHTML() { return '<div role="tabpanel"><p>' + (syncVal === 'npm' ? npmCmd : yarnCmd) + '</p></div>'; },
            getAttribute: (k) => k === 'role' ? 'tabpanel' : null,
            hasAttribute: () => false,
            getBoundingClientRect: () => ({ width: 400, height: 60 }),
        };
        const tNpm = mkBtn('npm', { role: 'tab', 'aria-selected': 'true' },
            (sel, self) => (sel === 'main' ? self : null),
            () => { syncVal = 'npm'; });
        const tYarn = mkBtn('yarn', { role: 'tab', 'aria-selected': 'false' },
            (sel, self) => (sel === 'main' ? self : null),
            () => { syncVal = 'yarn'; });
        const container = {
            nodeType: 1,
            querySelector: (s) => s === '[role="tabpanel"]' ? panel : null,
            querySelectorAll: (s) => s === '[role="tabpanel"]' ? [panel] : [],
        };
        const tl = {
            nodeType: 1,
            parentElement: container,
            querySelectorAll: () => [tNpm, tYarn],
            closest: () => null,
            getAttribute: () => null,
            hasAttribute: () => false,
            getBoundingClientRect: () => ({ width: 200, height: 40 }),
        };
        return { tl, panel, container };
    };
    const g1 = makeSyncGroup('npm init', 'yarn create');
    const g2 = makeSyncGroup('npm test', 'yarn test');
    const articleParent = {
        nodeType: 1,
        querySelector: (s) => s === '[role="tabpanel"]' ? g1.panel : null,
        querySelectorAll: (s) => s === '[role="tabpanel"]' ? [g1.panel, g2.panel] : [],
    };
    g1.container.parentElement = articleParent;
    g2.container.parentElement = articleParent;
    const syncRes = await runReveal((sb) => {
        sb.document.querySelectorAll = (sel) => {
            if (sel.includes('main')) return [{ nodeType: 1, contains: () => true }];
            if (sel === '[role="tablist"]') return [g1.tl, g2.tl];
            return [];
        };
    }, { mode: 'tabs', scrollSteps: 0, budgetMs: 3000 });
    if (!syncRes.revealed_panels.some(p => p.html.includes('yarn create'))
        || !syncRes.revealed_panels.some(p => p.html.includes('yarn test'))) {
        throw new Error('synchronized multi-tablist scoping failed: ' + JSON.stringify(syncRes));
    }

    // 4. Path mutation aborts cleanly with warning.
    const navTab = mkBtn('Pricing', { role: 'tab', 'aria-selected': 'false' },
        (sel, self) => (sel === 'main' ? self : null),
        () => {});
    const navTablist = {
        nodeType: 1,
        querySelectorAll: () => [navTab],
        closest: () => null,
        getAttribute: () => null,
        hasAttribute: () => false,
        getBoundingClientRect: () => ({ width: 200, height: 40 }),
    };
    const navRes = await runReveal((sb) => {
        navTab.click = () => { sb.location.pathname = '/pricing'; };
        sb.document.querySelectorAll = (sel) => {
            if (sel.includes('main')) return [{ nodeType: 1, contains: () => true }];
            if (sel === '[role="tablist"]') return [navTablist];
            return [];
        };
    }, { mode: 'tabs', scrollSteps: 0, budgetMs: 2000 });
    if (!navRes.navigated || !navRes.warning) {
        throw new Error('navigation abort failed: ' + JSON.stringify(navRes));
    }

    // 5. Sandpack/CodeMirror-style tablist with no aria-controls and no role="tabpanel"
    // nested several wrappers deep inside a single-tablist widget container.
    let activeFile = 'App.js';
    const editorBody = {
        nodeType: 1, tagName: 'DIV',
        get childNodes() { return [{ nodeType: 3, nodeValue: activeFile === 'App.js' ? 'export default App' : 'export function createConnection() {}' }]; },
        get outerHTML() { return '<pre><code>' + (activeFile === 'App.js' ? 'export default App' : 'export function createConnection() {}') + '</code></pre>'; },
        getAttribute: () => null,
        hasAttribute: () => false,
        getBoundingClientRect: () => ({ width: 500, height: 120 }),
    };
    const spAppTab = mkBtn('App.js', { role: 'tab', 'aria-selected': 'true' },
        (sel, self) => (sel === 'main' ? self : null),
        () => { activeFile = 'App.js'; });
    const spChatTab = mkBtn('chat.js', { role: 'tab', 'aria-selected': 'false' },
        (sel, self) => (sel === 'main' ? self : null),
        () => { activeFile = 'chat.js'; });
    const spTablist = {
        nodeType: 1, tagName: 'DIV',
        querySelectorAll: () => [spAppTab, spChatTab],
        closest: () => null,
        getAttribute: () => null,
        hasAttribute: () => false,
        getBoundingClientRect: () => ({ width: 200, height: 40 }),
    };
    const spHeader = {
        nodeType: 1, tagName: 'DIV',
        children: [spTablist],
        contains: (n) => n === spHeader || n === spTablist || n === spAppTab || n === spChatTab,
        querySelector: () => null,
        querySelectorAll: (s) => s === '[role="tablist"]' ? [spTablist] : [],
        getAttribute: () => null,
        hasAttribute: () => false,
    };
    spTablist.parentElement = spHeader;
    const spWidget = {
        nodeType: 1, tagName: 'DIV',
        children: [spHeader, editorBody],
        contains: (n) => n === spWidget || spHeader.contains(n) || n === editorBody,
        querySelector: () => null,
        querySelectorAll: (s) => s === '[role="tablist"]' ? [spTablist] : [],
        getAttribute: () => null,
        hasAttribute: () => false,
    };
    spHeader.parentElement = spWidget;
    editorBody.parentElement = spWidget;
    const spRes = await runReveal((sb) => {
        sb.document.querySelectorAll = (sel) => {
            if (sel.includes('main')) return [{ nodeType: 1, contains: () => true }];
            if (sel === '[role="tablist"]') return [spTablist];
            return [];
        };
    }, { mode: 'tabs', scrollSteps: 0, budgetMs: 3000 });
    if (!spRes.revealed_panels.some(p => p.label === 'chat.js' && p.html.includes('createConnection'))) {
        throw new Error('non-tabpanel Sandpack tablist reveal failed: ' + JSON.stringify(spRes));
    }
})().catch((e) => {
    console.error(e);
    process.exit(1);
});
"#.replace("__SCRIPT_JSON__", &serde_json::to_string(&script_js).unwrap());
    let harness_path = dir.path().join("verify_reveal.js");
    fs::write(&harness_path, test_js).unwrap();
    let out = std::process::Command::new(&node_bin)
        .arg(&harness_path)
        .output()
        .expect("failed to execute node");
    assert!(
        out.status.success(),
        "Node reveal_script.js test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn rc17_renderer_is_rejected_before_launch_even_with_matching_wire_and_lifecycle() {
    let dir = state_dir_with_cef();
    let bin = dir.path().join("cef/pleb-renderer");
    let log = dir.path().join("launches");
    write_executable(
        &bin,
        &format!(
            r#"#!/bin/sh
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
echo launched >> {log:?}
exit 1
"#,
        ),
    );
    let status = probe_renderer_binary(&bin).to_status();
    assert_eq!(status.status, "protocol_mismatch");
    assert!(status.found_protocol.unwrap().contains("egress-v1"));
    let err = CefRenderer::new_direct(dir.path().to_path_buf(), None, false)
        .render(
            "https://mock.example/upgrade",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>());
    assert!(err.to_string().contains("rebuild"));
    assert!(err.to_string().contains(EXPECTED_POLICY_REVISION));
    assert!(!log.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_unsandboxed_renderer_and_invalid_banners_fail_closed_before_url_delivery() {
    // 1. Legacy v6-meta binary missing PLEB_RENDERER_SANDBOX=sandbox-v1 is rejected by disk probe
    //    with zero launches and zero URL delivery.
    let legacy_dir = state_dir_with_cef();
    let legacy_bin = legacy_dir.path().join("cef/pleb-renderer");
    let legacy_log = legacy_dir.path().join("legacy.log");
    write_executable(
        &legacy_bin,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\necho launched >> {:?}\nexit 0\n",
            legacy_log
        ),
    );
    assert!(matches!(
        probe_renderer_binary(&legacy_bin),
        RendererProbe::ProtocolMismatch {
            found: Some(ref f),
            ..
        } if f.contains("unsandboxed")
    ));
    let legacy_renderer = CefRenderer::new_direct(legacy_dir.path().to_path_buf(), None, false);
    let err = legacy_renderer
        .render(
            "https://mock.example/legacy",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>());
    assert!(!legacy_log.exists(), "legacy binary must never be launched");

    // 1b. Legacy v6-meta + sandbox-v1 binary missing PLEB_RENDERER_POLICY=egress-v2 is also
    //     rejected by disk probe before launch with zero URL delivery.
    let legacy_egress_dir = state_dir_with_cef();
    let legacy_egress_bin = legacy_egress_dir.path().join("cef/pleb-renderer");
    let legacy_egress_log = legacy_egress_dir.path().join("legacy-egress.log");
    write_executable(
        &legacy_egress_bin,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\necho launched >> {:?}\nexit 0\n",
            legacy_egress_log
        ),
    );
    assert!(matches!(
        probe_renderer_binary(&legacy_egress_bin),
        RendererProbe::ProtocolMismatch {
            found: Some(ref f),
            ..
        } if f.contains("legacy-egress")
    ));
    let legacy_egress_renderer =
        CefRenderer::new_direct(legacy_egress_dir.path().to_path_buf(), None, false);
    let err = legacy_egress_renderer
        .render(
            "https://mock.example/legacy-egress",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>());
    assert!(
        !legacy_egress_log.exists(),
        "pre-egress-v2 binary must never be launched"
    );

    // 2. Malformed / contradictory / wrong-platform / oversized banners fail with CefProtocolError,
    //    exactly 1 launch, and 0 URLs written.
    let wrong_platform = if expected_platform_sandbox() == "macos_seatbelt" {
        "linux_namespace_seccomp"
    } else {
        "macos_seatbelt"
    };
    let oversized = format!(
        "{{\"ready\":true,\"protocol\":\"v6-meta\",\"sandbox_capability\":\"sandbox-v1\",\"policy_revision\":\"egress-v2\",\"renderer_sandbox\":{{\"verified\":true,\"platform\":\"{}\",\"detail\":\"{}\"}}}}",
        expected_platform_sandbox(),
        "x".repeat(70 * 1024)
    );
    let protocol_cases = [
        (
            "stale_policy_despite_current_disk_marker",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
                expected_platform_sandbox()
            ),
        ),
        (
            "missing_policy_revision",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
                expected_platform_sandbox()
            ),
        ),
        (
            "missing_sandbox_evidence",
            r#"{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v2"}"#.to_string(),
        ),
        (
            "contradictory_unverified",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v2","renderer_sandbox":{{"verified":false,"platform":"{}"}}}}"#,
                expected_platform_sandbox()
            ),
        ),
        (
            "wrong_platform",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v2","renderer_sandbox":{{"verified":true,"platform":"{wrong_platform}"}}}}"#
            ),
        ),
        (
            "unknown_error_kind",
            r#"{"ready":false,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v2","error":"boom","error_kind":"mystery_kind"}"#.to_string(),
        ),
        ("malformed_json", "not-json".to_string()),
        ("oversized_banner", oversized),
    ];

    for (case_name, banner_line) in protocol_cases {
        let dir = state_dir_with_cef();
        let bin = dir.path().join("cef/pleb-renderer");
        let launch_log = dir.path().join("launches.log");
        let stdin_log = dir.path().join("stdin.log");
        let script = format!(
            r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import sys
with open({launch_log:?}, "a") as f:
    f.write("launch\n")
sys.stdout.write({banner_line:?} + "\n")
sys.stdout.flush()
data = sys.stdin.read()
if data:
    with open({stdin_log:?}, "a") as f:
        f.write(data)
"#,
            launch_log = launch_log,
            banner_line = banner_line,
            stdin_log = stdin_log,
        );
        write_executable(&bin, &script);
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            cef_renderer_executable: Some(bin),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();
        let err = fetch_document(
            &ctx,
            "https://mock.example/protocol-case",
            &FetchOptions {
                render: RenderMode::Cef,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, FetchError::CefUnavailable(_)),
            "{case_name}: expected CefUnavailable, got {err:?}"
        );
        assert_eq!(
            fs::read_to_string(&launch_log).unwrap(),
            "launch\n",
            "{case_name}: must not relaunch on protocol failure"
        );
        assert!(
            !stdin_log.exists(),
            "{case_name}: must not deliver any URL after failed handshake"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn typed_sandbox_failure_and_early_eof_fail_closed_without_retries() {
    // 1. Typed sandbox_init_failed -> CefSandboxError -> FetchError::CefUnavailable (1 launch, 0 URLs).
    let dir = state_dir_with_cef();
    let bin = dir.path().join("cef/pleb-renderer");
    let launch_log = dir.path().join("launches.log");
    let stdin_log = dir.path().join("stdin.log");
    write_executable(
        &bin,
        &format!(
            r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
with open({launch_log:?}, "a") as f:
    f.write("launch\n")
sys.stderr.write("seatbelt policy denied\n")
sys.stderr.flush()
sys.stdout.write(json.dumps({{
    "ready": False,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v2",
    "lifecycle_capability": "lifecycle-v2",
    "renderer_sandbox": {{"verified": False, "platform": {platform:?}, "detail": "file_probe=unblocked"}},
    "error": "sandbox policy failed",
    "error_kind": "sandbox_init_failed"
}}) + "\n")
sys.stdout.flush()
data = sys.stdin.read()
if data:
    with open({stdin_log:?}, "a") as f:
        f.write(data)
"#,
            launch_log = launch_log,
            stdin_log = stdin_log,
            platform = expected_platform_sandbox(),
        ),
    );
    let direct = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);
    let err = direct
        .render(
            "https://mock.example/sandbox-fail",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefSandboxError>(), "got {err:?}");
    assert!(err.to_string().contains("sandbox policy failed"));
    assert_eq!(fs::read_to_string(&launch_log).unwrap(), "launch\n");

    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        cef_renderer_executable: Some(bin),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();
    let fetch_err = fetch_document(
        &ctx,
        "https://mock.example/sandbox-fail",
        &FetchOptions {
            render: RenderMode::Cef,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(fetch_err, FetchError::CefUnavailable(_)));
    assert_eq!(fetch_err.exit_code(), 8);
    assert_eq!(fs::read_to_string(&launch_log).unwrap(), "launch\nlaunch\n");
    assert!(!stdin_log.exists());

    // 2. Early EOF before banner -> CefStartupError retaining exit status and stderr (1 launch).
    let eof_dir = state_dir_with_cef();
    let eof_bin = eof_dir.path().join("cef/pleb-renderer");
    let eof_log = eof_dir.path().join("launches.log");
    write_executable(
        &eof_bin,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\necho launch >> {:?}\necho 'missing dylib diagnostic' >&2\nexit 42\n",
            eof_log
        ),
    );
    let eof_direct = CefRenderer::new_direct(eof_dir.path().to_path_buf(), None, false);
    let err = eof_direct
        .render(
            "https://mock.example/early-eof",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefStartupError>(), "got {err:?}");
    let text = err.to_string();
    assert!(text.contains("exit code 42"), "{text}");
    assert!(text.contains("missing dylib diagnostic"), "{text}");
    assert_eq!(fs::read_to_string(&eof_log).unwrap(), "launch\n");
}

#[cfg(unix)]
#[tokio::test]
async fn early_exit_collects_late_stderr_without_waiting_for_an_inherited_pipe() {
    let dir = state_dir_with_cef();
    let log = dir.path().join("events");
    // Only the parent owns stdout. The helper writes after the parent exits,
    // then holds stderr open until the client closes stdin or the failsafe fires.
    write_executable(
        &dir.path().join("cef/pleb-renderer"),
        &format!(
            r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import os, select, time
with open({log:?}, "ab", buffering=0) as events:
    events.write(b"launch\n")
    os.write(2, b"discarded prefix\n" + b"x" * 65536)
    if os.fork():
        os._exit(42)
    os.close(1)
    time.sleep(0.05)
    os.write(2, b"delayed startup diagnostic\n")
    if select.select([0], [], [], 4)[0]:
        events.write(b"url\n" if os.read(0, 1) else b"closed\n")
    else:
        events.write(b"timeout\n")
"#
        ),
    );
    let renderer = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);
    let start = std::time::Instant::now();
    let err = renderer
        .render(
            "https://mock.example/early-exit",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2), "{err:?}");
    assert!(err.is::<CefStartupError>(), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("exit code 42"), "{message}");
    let tail = message.split_once("Renderer stderr:\n").unwrap().1;
    assert!(tail.ends_with("delayed startup diagnostic"));
    assert_eq!(tail.len(), 65536 - 1); // trailing LF is trimmed
    assert!(!tail.contains("discarded prefix"));
    assert!(!renderer.has_live_process());
    tokio::time::timeout(Duration::from_secs(1), async {
        while fs::read(&log).unwrap() == b"launch\n" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("helper must see stdin close");
    assert_eq!(fs::read_to_string(log).unwrap(), "launch\nclosed\n");
}

#[test]
fn daemon_v6_header_decodes_additive_cef_startup_failure_compatibly() {
    #[derive(serde::Deserialize)]
    struct LegacyDaemonResponseHeader {
        ok: bool,
        error: Option<String>,
        error_kind: Option<TransportErrorKind>,
    }

    let hdr = pleb::daemon::DaemonResponseHeader::err(
        "sandbox init refused",
        Some(TransportErrorKind::LoadError),
        None,
    )
    .with_cef_startup_failure(Some(CefStartupFailureKind::SandboxInitializationFailed));
    let wire = serde_json::to_string(&hdr).unwrap();

    // Older v6 readers lacking `cef_startup_failure` still decode cleanly with `LoadError`.
    let legacy: LegacyDaemonResponseHeader = serde_json::from_str(&wire).unwrap();
    assert!(!legacy.ok);
    assert_eq!(legacy.error.as_deref(), Some("sandbox init refused"));
    assert_eq!(legacy.error_kind, Some(TransportErrorKind::LoadError));

    // Current v6 readers preserve the typed `cef_startup_failure` discriminator.
    let current: pleb::daemon::DaemonResponseHeader = serde_json::from_str(&wire).unwrap();
    assert_eq!(
        current.cef_startup_failure,
        Some(CefStartupFailureKind::SandboxInitializationFailed)
    );
}

#[tokio::test]
async fn cef_renderer_blocks_non_http_userinfo_and_unsafe_final_url() {
    let dir = state_dir_with_cef();
    let bin = dir.path().join("cef/pleb-renderer");
    let platform = if cfg!(target_os = "macos") {
        "macos_seatbelt"
    } else {
        "linux_namespace_seccomp"
    };
    let ready = format!(
        r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v2","lifecycle_capability":"lifecycle-v2","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
        platform
    );
    let body = "<html><body>secret metadata</body></html>";
    let resp_hdr = format!(
        r#"{{"status_code":200,"final_url":"http://169.254.169.254/latest/meta-data/","html_bytes":{},"meta_bytes":0,"error":null,"error_kind":null}}"#,
        body.len()
    );
    write_executable(
        &bin,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\nprintf '%s\\n' '{}'\nwhile IFS= read -r _line; do\n  printf '%s\\n' '{}'\n  printf '%s' '{}'\ndone\n",
            ready, resp_hdr, body
        ),
    );

    let renderer = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);

    // 1. Non-HTTP(S) scheme rejected before launching/requesting.
    let err = renderer
        .render(
            "file:///etc/passwd",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::RedirectBlocked)
    );

    // 2. Embedded userinfo rejected.
    let err = renderer
        .render(
            "https://user:pass@example.com/",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::RedirectBlocked)
    );

    // 3. Defense-in-depth rejects unsafe final_url reported by renderer.
    let err = renderer
        .render(
            "https://example.com/start",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::RedirectBlocked)
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires staged v6-meta/lifecycle-v2 CEF renderer; run explicitly via --ignored"]
async fn live_cef_renderer_survives_fragments_and_hanging_resources() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let renderer_path = require_live_cef_renderer_path();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let page_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&page_hits);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (status, body) = match req.split_whitespace().nth(1).unwrap_or("/") {
                    "/page" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ("200 OK", "<main><p>Plain page text.</p></main>")
                    }
                    "/image" => (
                        "200 OK",
                        "<main><p>Text beside an image.</p><img src=/hang></main>",
                    ),
                    "/missing" => (
                        "404 Not Found",
                        "<main><p>No such page.</p><script async src=/hang></script></main>",
                    ),
                    "/script" => (
                        "200 OK",
                        "<head><script src=/hang></script></head><p>Text after a script.</p>",
                    ),
                    "/stops" => (
                        "200 OK",
                        "<p>Stops itself.</p><img src=/hang><script>setTimeout(()=>stop(),300)</script>",
                    ),
                    "/spins-later" => (
                        "200 OK",
                        "<p>Fine at first.</p><script>setTimeout(()=>{for(;;);},2500)</script>",
                    ),
                    "/leaves-slowly" => (
                        "200 OK",
                        "<p>Slow to leave.</p><script>onbeforeunload=()=>{};onunload=()=>{const end=Date.now()+900;while(Date.now()<end);}</script>",
                    ),
                    "/odd%7Cpath" => ("200 OK", "<p>Odd path.</p>"),
                    "/odd%257Cpath" => ("200 OK", "<p>Literal percent.</p>"),
                    "/odd%5Epath?x=|" => ("200 OK", "<p>Escaped caret.</p>"),
                    "/part%2Ftwo?x=1" => ("200 OK", "<p>Encoded slash.</p>"),
                    "/part/two?x=1" => ("200 OK", "<p>Path separator.</p>"),
                    "/late" => (
                        "200 OK",
                        "<main><p>Early text on the page.</p></main><script defer src=/hang></script>",
                    ),
                    "/spins" => (
                        "200 OK",
                        "<p>Spins.</p><script>setTimeout(()=>{for(;;);},100)</script>",
                    ),
                    _ => {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state_dir = TempStateDir::new();
    let cache_dir = state_dir.path().join("cef-cache");
    fs::create_dir_all(&cache_dir).unwrap();
    let renderer = CefRenderer::new_direct(state_dir.path().to_path_buf(), None, false)
        .with_cache_dir(cache_dir)
        .with_renderer_executable(Some(renderer_path.clone()));
    let options = CefRenderOptions::default();
    let render = |path: &'static str, secs| {
        let url = format!("http://{addr}{path}");
        let (renderer, options) = (&renderer, &options);
        async move {
            renderer
                .render(&url, options, Duration::from_secs(secs))
                .await
        }
    };

    for (n, path) in ["/page#a", "/page#a", "/page#b", "/page", "/page#a"]
        .into_iter()
        .enumerate()
    {
        let page = render(path, 15)
            .await
            .unwrap_or_else(|err| panic!("render {n} of {path}: {err:#}"));
        assert_eq!(page.status_code, 200);
        assert!(page.html.contains("Plain page text."));
        assert_eq!(page_hits.load(Ordering::SeqCst), n + 1);
    }

    for (path, status, text) in [
        ("/image", 200, "Text beside an image."),
        ("/missing", 404, "No such page."),
    ] {
        let page = render(path, 4)
            .await
            .unwrap_or_else(|err| panic!("render of {path}: {err:#}"));
        assert_eq!(page.status_code, status);
        assert!(page.html.contains(text));
        let warning = page.capture_meta.reveal_warning.unwrap_or_default();
        assert!(warning.contains("still loading"), "warning: {warning}");
        assert!(page.capture_meta.still_loading);

        // A page that never answers must not come back as the one abandoned before it.
        let err = render("/never", 3).await.map(|page| page.html).unwrap_err();
        assert!(
            format!("{err:#}").contains("before main frame commit"),
            "{err:#}"
        );
    }

    // The second request differs only by its fragment from a page that failed to render.
    for path in ["/script", "/script#x"] {
        let err = render(path, 3).await.map(|page| page.html).unwrap_err();
        assert!(format!("{err:#}").contains("page was parsed"), "{err:#}");
    }

    let page = render("/stops", 6)
        .await
        .expect("a page may stop its own load");
    assert_eq!(page.status_code, 200);
    assert!(page.html.contains("Stops itself.") && !page.capture_meta.still_loading);

    // A page stuck in its own script must not take the next one down with it.
    let err = render("/spins", 4).await.map(|page| page.html).unwrap_err();
    assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    let page = render("/page", 15)
        .await
        .expect("the browser is usable again");
    assert!(page.capture_meta.reveal_warning.is_none());
    render("/spins-later", 8).await.expect("not stuck yet");
    tokio::time::sleep(Duration::from_secs(3)).await;
    // This render may still meet the stuck process, but the one after it must not.
    let _ = render("/page", 4).await;
    render("/page", 15)
        .await
        .expect("the stuck browser was replaced");

    // The next page waits for the old one to leave, whether or not it is the same page.
    for path in ["/leaves-slowly#a", "/leaves-slowly#b", "/page#c"] {
        let page = render(path, 10)
            .await
            .unwrap_or_else(|err| panic!("{path}: {err:#}"));
        assert_eq!(page.status_code, 200, "{path}");
        assert_eq!(page.html.contains("Slow to leave."), path != "/page#c");
    }

    // Check Chromium's actual wire target and the URL of the committed
    // frame. Distinct encodings must never return the previous document.
    for (path, canonical, text) in [
        ("/odd|path#a", "/odd%7Cpath#a", "Odd path."),
        ("/odd|path#b", "/odd%7Cpath#b", "Odd path."),
        ("/odd%257Cpath", "/odd%257Cpath", "Literal percent."),
        ("/odd^path?x=|", "/odd%5Epath?x=|", "Escaped caret."),
        ("/part%2Ftwo?x=1", "/part%2Ftwo?x=1", "Encoded slash."),
        ("/part/two?x=1", "/part/two?x=1", "Path separator."),
    ] {
        let page = render(path, 8)
            .await
            .unwrap_or_else(|err| panic!("{path}: {err:#}"));
        assert_eq!(page.status_code, 200, "{path}");
        assert_eq!(page.final_url, format!("http://{addr}{canonical}"));
        assert!(page.html.contains(text), "{path}");
    }
    drop(renderer);

    // Text missing from a page that was still loading is not certified as absent.
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state_dir.path().to_path_buf(),
        cef_renderer_executable: Some(renderer_path),
        cef_timeout: Duration::from_secs(5),
        use_daemon: false,
        ..Default::default()
    })
    .unwrap();
    for (path, certified) in [("/page", true), ("/late", false)] {
        let mut options = FetchOptions {
            render: RenderMode::Cef,
            ..Default::default()
        };
        options.extract.find = Some("needle".into());
        let doc = fetch_document(&ctx, &format!("http://{addr}{path}"), &options)
            .await
            .unwrap();
        let found = doc.find_result.expect("find was requested");
        assert_eq!(found.certified_absent, certified, "{path}: {}", doc.content);
    }

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires staged v6-meta/lifecycle-v2 CEF renderer; run explicitly via --ignored"]
async fn live_cef_renderer_blocks_imds_ssrf_redirect() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let renderer_path = require_live_cef_renderer_path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let renderer = CefRenderer::new_direct(state.path().to_path_buf(), None, false)
        .with_renderer_executable(Some(renderer_path))
        .with_require_lifecycle_capability(true);
    let url = format!("http://127.0.0.1:{}/redir-imds", addr.port());
    let err = renderer
        .render(&url, &CefRenderOptions::default(), Duration::from_secs(20))
        .await
        .unwrap_err();
    server.abort();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::RedirectBlocked),
        "expected RedirectBlocked for 127.0.0.1 -> 169.254.169.254 CEF redirect, got: {err:?}"
    );
}

#[tokio::test]
async fn cef_renderer_preserves_typed_size_protocol_errors_and_recycles_on_crash() {
    let platform = if cfg!(target_os = "macos") {
        "macos_seatbelt"
    } else {
        "linux_namespace_seccomp"
    };
    let ready = format!(
        r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v2","lifecycle_capability":"lifecycle-v2","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
        platform
    );

    // 1. Oversized html_bytes returns typed ResponseTooLargeError (not untyped Network error).
    let dir_big = state_dir_with_cef();
    let bin_big = dir_big.path().join("cef/pleb-renderer");
    let big_hdr = r#"{"status_code":200,"final_url":"https://example.com/big","html_bytes":134217728,"meta_bytes":0,"error":null,"error_kind":null}"#;
    write_executable(
        &bin_big,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\nprintf '%s\\n' '{}'\nIFS= read -r _line\nprintf '%s\\n' '{}'\n",
            ready, big_hdr
        ),
    );
    let r_big = CefRenderer::new_direct(dir_big.path().to_path_buf(), None, false);
    let err_big = r_big
        .render(
            "https://example.com/big",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err_big),
        Some(TransportErrorKind::ResponseTooLarge),
        "expected ResponseTooLarge, got {err_big:?}"
    );

    // 2. Render-process termination (renderer_terminated=true) drops the child so the next render spawns fresh.
    let dir_crash = state_dir_with_cef();
    let bin_crash = dir_crash.path().join("cef/pleb-renderer");
    let launch_log = dir_crash.path().join("launches.log");
    let crash_hdr = r#"{"status_code":0,"final_url":"https://example.com/crash","html_bytes":0,"meta_bytes":0,"error":"render process terminated (status=3, error_code=11)","error_kind":"load_error","renderer_terminated":true}"#;
    write_executable(
        &bin_crash,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\necho launch >> {:?}\nprintf '%s\\n' '{}'\nwhile IFS= read -r _line; do\n  printf '%s\\n' '{}'\ndone\n",
            launch_log, ready, crash_hdr
        ),
    );
    let r_crash = CefRenderer::new_direct(dir_crash.path().to_path_buf(), None, false);
    for _ in 0..2 {
        let err = r_crash
            .render(
                "https://example.com/crash",
                &CefRenderOptions::default(),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::LoadError),
            "{err:?}"
        );
        assert!(
            !r_crash.has_live_process(),
            "crashed renderer must be evicted immediately"
        );
    }
    assert_eq!(
        fs::read_to_string(&launch_log).unwrap(),
        "launch\nlaunch\n",
        "crashed renderer must not be reused across renders"
    );
}

#[tokio::test]
async fn cef_renderer_rejects_escaped_or_symlinked_cache_dir_without_launching_chromium() {
    let dir = state_dir_with_cef();
    let evidence = dir.path().join("evidence");
    fs::create_dir_all(&evidence).unwrap();
    let launched_flag = dir.path().join("launched.flag");
    let renderer_bin = dir.path().join("cef/pleb-renderer");
    write_executable(
        &renderer_bin,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\ntouch {:?}\nexit 1\n",
            launched_flag
        ),
    );

    // 1. Lexical `..` escape (`cef-cache/../evidence`) fails closed without launching renderer.
    let traversal = dir.path().join("cef-cache").join("..").join("evidence");
    let r_trav = CefRenderer::new_direct(dir.path().to_path_buf(), None, false)
        .with_cache_dir(traversal)
        .with_renderer_executable(Some(renderer_bin.clone()));
    let err = r_trav
        .render(
            "https://example.com/",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .expect_err("parent traversal cache_dir must fail closed");
    assert!(err.to_string().contains("parent traversal"), "{err:#}");
    assert!(!evidence.join("CACHEDIR.TAG").exists());
    assert!(
        !launched_flag.exists(),
        "renderer must never launch when cache_dir fails containment"
    );

    // 2. Existing symlinked slot (`cef-cache/direct -> evidence`) fails closed without launching.
    #[cfg(unix)]
    {
        let cache_root = dir.path().join("cef-cache");
        fs::create_dir_all(&cache_root).unwrap();
        let symlink_slot = cache_root.join("direct");
        std::os::unix::fs::symlink(&evidence, &symlink_slot).unwrap();
        let r_sym = CefRenderer::new_direct(dir.path().to_path_buf(), None, false)
            .with_cache_dir(symlink_slot.clone())
            .with_renderer_executable(Some(renderer_bin.clone()));
        let err = r_sym
            .render(
                "https://example.com/",
                &CefRenderOptions::default(),
                Duration::from_secs(5),
            )
            .await
            .expect_err("symlinked cef-cache slot must fail closed");
        assert!(err.to_string().contains("symlinked"), "{err:#}");
        assert!(!evidence.join("CACHEDIR.TAG").exists());
        assert!(
            !launched_flag.exists(),
            "renderer must never launch when cef-cache slot is a symlink"
        );

        // 3. Reverse root alias (e.g. state_dir canonicalized to `/private/tmp/...` on macOS
        //    while cache_dir uses `/tmp/.../cef-cache/direct`) must ALSO fail closed.
        let canon_state = fs::canonicalize(dir.path()).unwrap();
        if canon_state != dir.path() {
            let r_alias = CefRenderer::new_direct(canon_state, None, false)
                .with_cache_dir(symlink_slot)
                .with_renderer_executable(Some(renderer_bin));
            let err = r_alias
                .render(
                    "https://example.com/",
                    &CefRenderOptions::default(),
                    Duration::from_secs(5),
                )
                .await
                .expect_err("reverse-aliased symlinked cef-cache slot must fail closed");
            assert!(err.to_string().contains("symlinked"), "{err:#}");
            assert!(
                !launched_flag.exists(),
                "renderer must never launch via reverse root alias"
            );
        }
    }
}

#[cfg(unix)]
const UBSAN_OPTIONS_VAL: &str = "halt_on_error=1:print_stacktrace=1";

#[cfg(unix)]
fn sanitizers_required() -> bool {
    if std::env::var("PLEB_REQUIRE_SANITIZERS").as_deref() == Ok("1") {
        return true;
    }
    if std::env::var("PLEB_ALLOW_UNSANITIZED_C_TESTS").as_deref() == Ok("1") {
        return false;
    }
    cfg!(any(target_os = "macos", target_os = "linux"))
}

#[cfg(unix)]
fn cc_supports_asan_ubsan(scratch_dir: &Path) -> bool {
    static VERIFIED_OK: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    let mut verified = VERIFIED_OK.lock().unwrap_or_else(|e| e.into_inner());
    if *verified {
        return true;
    }
    let probe_src = scratch_dir.join("asan_probe.c");
    let probe_bin = scratch_dir.join("asan_probe");
    if fs::write(&probe_src, "int main(void) { return 0; }\n").is_err() {
        return false;
    }
    let compiled = std::process::Command::new("cc")
        .args([
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fsanitize=address,undefined",
            "-fno-sanitize-recover=all",
            "-fno-omit-frame-pointer",
        ])
        .arg(&probe_src)
        .arg("-o")
        .arg(&probe_bin)
        .output();
    let Ok(out) = compiled else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let mut run = std::process::Command::new(&probe_bin);
    run.env("UBSAN_OPTIONS", UBSAN_OPTIONS_VAL);
    if cfg!(target_os = "macos") {
        run.env("ASAN_OPTIONS", "detect_leaks=0");
    }
    let ok = run.output().is_ok_and(|o| o.status.success());
    if ok {
        *verified = true;
    }
    ok
}

#[cfg(unix)]
fn cc_supports_tsan(scratch_dir: &Path, compiler: &str) -> bool {
    let probe_src = scratch_dir.join("tsan_probe.c");
    let probe_bin = scratch_dir.join("tsan_probe");
    if fs::write(
        &probe_src,
        "#include <pthread.h>\nstatic void* f(void* p){return p;}\nint main(void){pthread_t t; if(pthread_create(&t,0,f,0)!=0)return 1; pthread_join(t,0); return 0;}\n",
    )
    .is_err()
    {
        return false;
    }
    let compiled = std::process::Command::new(compiler)
        .args([
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-pthread",
            "-fsanitize=thread",
            "-fno-omit-frame-pointer",
        ])
        .arg(&probe_src)
        .arg("-o")
        .arg(&probe_bin)
        .output();
    let Ok(out) = compiled else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    std::process::Command::new(&probe_bin)
        .env("TSAN_OPTIONS", "halt_on_error=1:second_deadlock_stack=1")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// The address this computer would use to reach a public IPv6 site, if it can. Nothing is sent.
#[cfg(unix)]
fn own_ipv6() -> Option<std::net::Ipv6Addr> {
    let socket = std::net::UdpSocket::bind("[::]:0").ok()?;
    socket.connect("[2606:4700:4700::1111]:443").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V6(ip) => Some(ip),
        std::net::IpAddr::V4(_) => None,
    }
}

#[cfg(unix)]
fn compile_ssrf_harness(dir: &Path, source: &str) -> PathBuf {
    let src = dir.join("harness.c");
    let bin = dir.join("harness");
    fs::write(&src, source).unwrap();
    let compile = std::process::Command::new("cc")
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef"))
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("cc compiler must be available");
    assert!(
        compile.status.success(),
        "C harness failed to compile:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    bin
}

#[test]
fn renderer_and_transport_agree_on_where_a_page_may_lead() {
    use pleb::policy::source::{leads_to_local, reaches_same_kind};
    use std::net::{IpAddr, SocketAddr};

    let dir = TempStateDir::new();
    // Prints what the C rule says for each pair of addresses, and then for a name.
    let bin = compile_ssrf_harness(
        dir.path(),
        r#"
#define _POSIX_C_SOURCE 200809L
#include <stdio.h>
#include "ssrf.h"

int main(int argc, char** argv) {
    for (int from = 1; from < argc; from++) {
        for (int to = 1; to < argc; to++) {
            putchar('0' + pleb_kinds_allow(pleb_host_kinds(argv[from]), pleb_host_kinds(argv[to])));
        }
    }
    putchar('0' + (pleb_host_kinds("localhost") == PLEB_KIND_LOOPBACK));
    return 0;
}
"#,
    );
    let mut addresses: Vec<IpAddr> = [
        "93.184.216.34",
        "2606:4700:4700::1111",
        "127.0.0.1",
        "0.0.0.0",
        "::1",
        "::",
        "::2",
        "::ffff:127.0.0.1",
        "::ffff:93.184.216.34",
        "169.254.169.254",
        "fe80::1",
        "fec0::1",
        "10.0.0.1",
        "192.168.1.1",
        "100.64.0.1",
        "203.0.113.9",
        "224.0.0.1",
        "fd00:ec2::254",
        "198.18.0.7",
        "198.20.0.7",
        "64:ff9b::5db8:d822",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::1",
    ]
    .iter()
    .map(|ip| ip.parse().unwrap())
    .collect();
    // This computer's own address, if it has a network. Connecting a UDP socket sends nothing.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    if socket.connect("192.0.2.1:9").is_ok() {
        addresses.push(socket.local_addr().unwrap().ip());
    }

    let out = std::process::Command::new(&bin)
        .args(addresses.iter().map(IpAddr::to_string))
        .output()
        .unwrap();
    assert!(out.status.success());
    let at = |ip: &IpAddr| [SocketAddr::new(*ip, 0)];
    let mut expected = String::new();
    for from in &addresses {
        for to in &addresses {
            let ok = !leads_to_local(&at(to)) || reaches_same_kind(&at(from), &at(to));
            expected.push(if ok { '1' } else { '0' });
        }
    }
    expected.push('1');
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}

#[test]
fn differential_c_ssrf_header_matches_rust_policy_and_passes_sanitizers() {
    use pleb::policy::is_local_or_private_host;
    use std::io::Write;

    let c_harness = r#"
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "ssrf.h"

static void run_parse_http_host_unit_checks(void) {
    char host[256];
    int has_userinfo = 0;

    assert(pleb_parse_http_host("https://Example.COM.:443/path?q=1#f", &has_userinfo, host, sizeof(host)) == 1);
    assert(has_userinfo == 0);
    assert(strcmp(host, "example.com") == 0);

    assert(pleb_parse_http_host("http://[2606:4700:4700::1111]:8080/ok", &has_userinfo, host, sizeof(host)) == 1);
    assert(has_userinfo == 0);
    assert(strcmp(host, "2606:4700:4700::1111") == 0);

    assert(pleb_parse_http_host("http://[::1]:8080/", &has_userinfo, host, sizeof(host)) == 1);
    assert(strcmp(host, "::1") == 0);
    assert(pleb_is_local_or_private_host(host) == 1);

    // Embedded userinfo rejected.
    assert(pleb_parse_http_host("https://user:pass@example.com/", &has_userinfo, host, sizeof(host)) == 0);
    assert(has_userinfo == 1);

    // Non-HTTP(S) schemes rejected.
    assert(pleb_parse_http_host("file:///etc/passwd", &has_userinfo, host, sizeof(host)) == 0);
    assert(pleb_parse_http_host("javascript:alert(1)", &has_userinfo, host, sizeof(host)) == 0);

    // Malformed / repeated / non-IPv6 bracketed hosts rejected.
    assert(pleb_parse_http_host("http://[[::1]]/", &has_userinfo, host, sizeof(host)) == 0);
    assert(pleb_parse_http_host("http://[::1]evil.com/", &has_userinfo, host, sizeof(host)) == 0);
    assert(pleb_parse_http_host("http://[example.com]/", &has_userinfo, host, sizeof(host)) == 0);
    assert(pleb_parse_http_host("http://[1.1.1.1]/", &has_userinfo, host, sizeof(host)) == 0);
    assert(pleb_parse_http_host("http://[::1/", &has_userinfo, host, sizeof(host)) == 0);
    assert(pleb_parse_http_host("http:///", &has_userinfo, host, sizeof(host)) == 0);
}

int main(void) {
    run_parse_http_host_unit_checks();

    // Read NUL-free lines from stdin and print "0" or "1" for each input host.
    char buf[1024];
    while (fgets(buf, (int)sizeof(buf), stdin) != NULL) {
        size_t len = strlen(buf);
        while (len > 0 && (buf[len - 1] == '\n' || buf[len - 1] == '\r')) {
            buf[--len] = '\0';
        }
        printf("%d\n", pleb_is_local_or_private_host(buf));
    }
    return 0;
}
"#;

    let dir = TempStateDir::new();
    let src = dir.path().join("diff_ssrf.c");
    let bin = dir.path().join("diff_ssrf");
    fs::write(&src, c_harness).unwrap();

    let use_sanitizers = cc_supports_asan_ubsan(dir.path());
    if sanitizers_required() {
        assert!(
            use_sanitizers,
            "ASan/UBSan toolchain must be available (install libasan/libubsan or set PLEB_ALLOW_UNSANITIZED_C_TESTS=1)"
        );
    }

    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    let mut cc = std::process::Command::new("cc");
    cc.args(["-std=c99", "-Wall", "-Wextra", "-Werror"]);
    if use_sanitizers {
        cc.args([
            "-fsanitize=address,undefined",
            "-fno-sanitize-recover=all",
            "-fno-omit-frame-pointer",
        ]);
    }
    let compile = cc
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("cc compiler must be available");
    assert!(
        compile.status.success(),
        "C SSRF differential harness failed to compile:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let oversized = format!("{}.com", "a".repeat(260));
    let mut cases: Vec<(&str, Option<bool>)> = vec![
        // Empty, dot-only, whitespace/control -> private (fail closed)
        ("", Some(true)),
        (".", Some(true)),
        ("...", Some(true)),
        (" ", Some(true)),
        (" 127.0.0.1", Some(true)),
        ("example.com ", Some(true)),
        ("example.com\t", Some(true)),
        // Bracket edge cases (repeated, nested, unmatched, non-IPv6)
        ("[", Some(true)),
        ("]", Some(true)),
        ("[]", Some(true)),
        ("[::1", Some(true)),
        ("::1]", Some(true)),
        ("[[::1]]", Some(true)),
        ("[[[localhost]]]", Some(true)),
        ("[[127.0.0.1]]", Some(true)),
        ("[[example.com]]", Some(true)),
        ("[[2606:4700:4700::1111]]", Some(true)),
        ("[127.0.0.1]", Some(true)),
        ("[1.1.1.1]", Some(true)),
        ("[example.com]", Some(true)),
        ("[::1].", Some(true)),
        ("[2606:4700:4700::1111].", Some(true)),
        // Local/reserved names & trailing dots
        ("localhost", Some(true)),
        ("LOCALHOST", Some(true)),
        ("localhost.", Some(true)),
        ("LOCALHOST..", Some(true)),
        ("api.localhost", Some(true)),
        ("api.localhost.", Some(true)),
        ("printer.local", Some(true)),
        ("printer.LOCAL.", Some(true)),
        ("metadata.internal", Some(true)),
        ("metadata.google.internal", Some(true)),
        // Bare decimal, hex, octal, shorthand IPv4 encodings
        ("0", Some(true)),
        ("2130706433", Some(true)),
        ("134744072", Some(true)),
        ("0x7f000001", Some(true)),
        ("0X7F000001", Some(true)),
        ("0x7f.0.0.1", Some(true)),
        ("0x7f.1", Some(true)),
        ("0x7f.0x0.0x0.0x1", Some(true)),
        ("127.0.0.0x1", Some(true)),
        ("0xa9fea9fe", Some(true)),
        ("0x08080808", Some(true)),
        ("0177.0.0.1", Some(true)),
        ("017700000001", Some(true)),
        ("127.0.0.01", Some(true)),
        ("01.1.1.1", Some(true)),
        ("127.1", Some(true)),
        ("10.1", Some(true)),
        ("169.254.43518", Some(true)),
        ("127..1", Some(true)),
        ("999.999.999.999", Some(true)),
        // Private / special IPv4 ranges (including 192.88.99.0/24!)
        ("0.0.0.0", Some(true)),
        ("0.12.34.56", Some(true)),
        ("10.0.0.1", Some(true)),
        ("100.64.0.1", Some(true)),
        ("100.127.255.254", Some(true)),
        ("127.0.0.1", Some(true)),
        ("127.0.0.1.", Some(true)),
        ("169.254.169.254", Some(true)),
        ("172.16.0.1", Some(true)),
        ("172.31.255.254", Some(true)),
        ("192.0.0.1", Some(true)),
        ("192.0.2.1", Some(true)),
        ("192.88.99.1", Some(true)),
        ("192.168.1.1", Some(true)),
        ("198.18.0.1", Some(true)),
        ("198.19.255.254", Some(true)),
        ("198.51.100.1", Some(true)),
        ("203.0.113.1", Some(true)),
        ("224.0.0.1", Some(true)),
        ("240.0.0.1", Some(true)),
        ("255.255.255.255", Some(true)),
        // Public IPv4 boundaries
        ("1.1.1.1", Some(false)),
        ("8.8.8.8", Some(false)),
        ("93.184.216.34", Some(false)),
        ("100.63.255.255", Some(false)),
        ("100.128.0.1", Some(false)),
        ("172.15.255.255", Some(false)),
        ("172.32.0.1", Some(false)),
        ("192.88.98.1", Some(false)),
        ("192.88.100.1", Some(false)),
        ("198.20.0.1", Some(false)),
        ("223.255.255.254", Some(false)),
        // IPv6 private, special, mapped, zone IDs, and public
        ("::", Some(true)),
        ("::1", Some(true)),
        ("[::1]", Some(true)),
        ("[::ffff:127.0.0.1]", Some(true)),
        ("::ffff:93.184.216.34", Some(true)),
        ("::93.184.216.34", Some(true)),
        ("64:ff9b::1", Some(true)),
        ("64:ff9b:1::1", Some(true)),
        ("100::1", Some(true)),
        ("2001::1", Some(true)),
        ("2001:1::1", Some(false)),
        ("2001:1::3", Some(false)),
        ("2001:1::4", Some(true)),
        ("2001:2::1", Some(true)),
        ("2001:3::1", Some(false)),
        ("2001:4:112::1", Some(false)),
        ("2001:30::1", Some(false)),
        ("2001:db8::1", Some(true)),
        ("[2001:db8::1]", Some(true)),
        ("2002::1", Some(true)),
        ("3fff::1", Some(true)),
        ("fc00::1", Some(true)),
        ("fe80::1", Some(true)),
        ("ff02::1", Some(true)),
        ("fe80::1%en0", Some(true)),
        ("[fe80::1%25en0]", Some(true)),
        ("127.0.0.1:8080", Some(true)),
        ("example.com:443", Some(true)),
        ("2606:4700:4700::1111", Some(false)),
        ("[2606:4700:4700::1111]", Some(false)),
        ("[2606:2800:220:1:248:1893:25c8:1946]", Some(false)),
        ("2606:4700::0177.0.0.1", Some(true)),
        ("[2606:4700::0177.0.0.1]", Some(true)),
        // Public domains (including hex-character domains & hyphenated IP-like names)
        ("example.com", Some(false)),
        ("example.com.", Some(false)),
        ("dead.cafe", Some(false)),
        ("ab.cd", Some(false)),
        ("0x-cdn.example.com", Some(false)),
        ("127-0-0-1.example.com", Some(false)),
        ("xn--bcher-kva.example", Some(false)),
    ];
    cases.push((oversized.as_str(), Some(true)));

    // This computer's own address, and others at growing distances from it. Which of those are
    // neighbours depends on the network, so for them the two sides only have to agree.
    let own = own_ipv6();
    let near: Vec<String> = own
        .iter()
        .flat_map(|ip| [0, 8, 63, 64, 72, 80, 88].map(|bit| u128::from(*ip) ^ (1 << bit)))
        .map(|ip| std::net::Ipv6Addr::from(ip).to_string())
        .collect();
    let own = own.map(|ip| ip.to_string());
    cases.extend(own.iter().map(|host| (host.as_str(), Some(true))));
    cases.extend(near.iter().map(|host| (host.as_str(), None)));

    let mut child = std::process::Command::new(&bin);
    if use_sanitizers {
        child.env("UBSAN_OPTIONS", UBSAN_OPTIONS_VAL);
        if cfg!(target_os = "macos") {
            child.env("ASAN_OPTIONS", "detect_leaks=0");
        }
    }
    let mut spawned = child
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to execute C SSRF harness");

    {
        let stdin = spawned.stdin.as_mut().unwrap();
        for (host, _) in &cases {
            stdin.write_all(host.as_bytes()).unwrap();
            stdin.write_all(b"\n").unwrap();
        }
    }

    let out = spawned.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "C SSRF harness failed (status={:?}):\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let results: Vec<bool> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| match l.trim() {
            "1" => true,
            "0" => false,
            other => panic!("unexpected C SSRF output line: {other:?}"),
        })
        .collect();
    assert_eq!(results.len(), cases.len(), "output line count mismatch");

    for ((host, expected), c_private) in cases.iter().zip(results) {
        let rust_private = is_local_or_private_host(host);
        assert_eq!(
            c_private, rust_private,
            "C/Rust SSRF drift for host={host:?}: c={c_private}, rust={rust_private}"
        );
        if let Some(exp) = expected {
            assert_eq!(
                rust_private, *exp,
                "unexpected SSRF classification for host={host:?}: got={rust_private}, expected={exp}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn c_protocol_browser_env_and_ssrf_pass_asan_ubsan() {
    let c_harness = r#"
#ifdef __linux__
#define _GNU_SOURCE
#endif
#define PLEB_WITH_LIFECYCLE 1
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "protocol.h"
#include "ssrf.h"

int main(void) {
    // 1. protocol.h JSON edge cases (truncation, surrogates, NUL escape, huge timeout, unknown keys).
    PlebRenderRequest req = {0};
    char err[256] = {0};

    assert(pleb_parse_request_line("{\"url\":\"https://example.com\",\"timeout_ms\":999999999999}", &req, err, sizeof(err)) == 0);
    assert(req.timeout_ms == 600000);
    pleb_render_request_free(&req);

    const char* bad_requests[] = {
        "",
        "[]",
        "{}",
        "{\"url\":\"\"}",
        "{\"url\":\"https://a.com\\\"",
        "{\"url\":\"https://a.com\\",
        "{\"url\":\"https://a.com\\u12\"}",
        "{\"url\":\"https://a.com\\u0000\"}",
        "{\"url\":\"https://a.com\\uD800\"}",
        "{\"url\":\"https://a.com\\uDC00\"}",
        "{\"url\":\"https://a.com\\uD800\\u0041\"}",
        "{\"url\":\"https://a.com\",\"timeout_ms\":0}",
        "{\"url\":\"https://a.com\",\"timeout_ms\":-5}",
        "{\"url\":\"https://a.com\",\"unknown\":1}",
        "{\"url\":\"https://a.com\"} trailing",
    };
    for (size_t i = 0; i < sizeof(bad_requests) / sizeof(bad_requests[0]); i++) {
        assert(pleb_parse_request_line(bad_requests[i], &req, err, sizeof(err)) != 0);
    }

    // 2. browser_environment.h JS string escaping edge cases (truncated UTF-8, U+2028/U+2029, controls).
    const char* js_inputs[] = {
        "",
        "plain selector [data-id='1']",
        "line\nbreak\r\t\"quote\"\\'slash\\",
        "\x01\x1f\x7f",
        "\xE2\x80\xA8\xE2\x80\xA9",
        "trunc1:\xE2",
        "trunc2:\xE2\x80",
    };
    for (size_t i = 0; i < sizeof(js_inputs) / sizeof(js_inputs[0]); i++) {
        char* esc = pleb_escape_js_string(js_inputs[i]);
        assert(esc != NULL);
        free(esc);
    }
    char* u2028 = pleb_escape_js_string("a\xE2\x80\xA8" "b\xE2\x80\xA9" "c");
    assert(u2028 != NULL);
    assert(strcmp(u2028, "a\\u2028b\\u2029c") == 0);
    free(u2028);

    char* poller = pleb_build_poller_js("div[data-x='1']", "M:", "E:", NULL, NULL, "all", 99, 5000, 999999);
    assert(poller != NULL);
    free(poller);

    // 3. Disk cache size parsing & safe positive clamping.
    uint64_t parsed = 0;
    assert(pleb_parse_disk_cache_size("134217728", &parsed) == 1 && parsed == 134217728ULL);
    assert(pleb_parse_disk_cache_size("0", &parsed) == 1 && parsed == PLEB_MIN_DISK_CACHE_SIZE_BYTES);
    assert(pleb_parse_disk_cache_size("1024", &parsed) == 1 && parsed == PLEB_MIN_DISK_CACHE_SIZE_BYTES);
    assert(pleb_parse_disk_cache_size("99999999999999999999999999", &parsed) == 1 &&
           parsed == PLEB_MAX_DISK_CACHE_SIZE_BYTES);
    assert(pleb_parse_disk_cache_size("", &parsed) == 0);
    assert(pleb_parse_disk_cache_size("-10", &parsed) == 0);
    assert(pleb_parse_disk_cache_size("128mb", &parsed) == 0);
    assert(pleb_parse_disk_cache_size("99999999999999999999999999x", &parsed) == 0);

    // 4. pleb_close_inherited_fds closes FDs > 2 while keeping 0, 1, 2 intact.
    int extra_pipe[2] = {-1, -1};
    assert(pipe(extra_pipe) == 0);
    assert(extra_pipe[0] > 2 && extra_pipe[1] > 2);
    pleb_close_inherited_fds();
    assert(fcntl(extra_pipe[0], F_GETFD) == -1 && errno == EBADF);
    assert(fcntl(extra_pipe[1], F_GETFD) == -1 && errno == EBADF);
    assert(fcntl(STDOUT_FILENO, F_GETFD) != -1);

    // 5. PlebFdLineReader multi-line buffering, CRLF stripping, and oversized line draining.
    int line_pipe[2] = {-1, -1};
    assert(pipe(line_pipe) == 0);
    const char* payload = "first\r\n0123456789abcdef\nthird\n";
    assert(write(line_pipe[1], payload, strlen(payload)) == (ssize_t)strlen(payload));
    close(line_pipe[1]);

    PlebFdLineReader lr;
    pleb_fd_line_reader_init(&lr, line_pipe[0]);
    char* line = NULL;
    int too_long = 0;

    assert(pleb_read_line_interruptible(&lr, -1, &line, 10, &too_long) == 1);
    assert(too_long == 0 && line != NULL && strcmp(line, "first") == 0);
    free(line);

    assert(pleb_read_line_interruptible(&lr, -1, &line, 10, &too_long) == 1);
    assert(too_long == 1 && line == NULL);

    assert(pleb_read_line_interruptible(&lr, -1, &line, 10, &too_long) == 1);
    assert(too_long == 0 && line != NULL && strcmp(line, "third") == 0);
    free(line);

    assert(pleb_read_line_interruptible(&lr, -1, &line, 10, &too_long) == 0);
    close(line_pipe[0]);

    // 6. ssrf.h spot checks under ASan/UBSan.
    assert(pleb_is_local_or_private_host("") == 1);
    assert(pleb_is_local_or_private_host("192.88.99.1") == 1);
    assert(pleb_is_local_or_private_host("[[::1]]") == 1);
    assert(pleb_is_local_or_private_host("2130706433") == 1);
    assert(pleb_is_local_or_private_host("0x7f000001") == 1);
    assert(pleb_is_local_or_private_host("[2606:4700:4700::1111]") == 0);
    assert(pleb_is_local_or_private_host("example.com") == 0);

    return 0;
}
"#;

    let dir = TempStateDir::new();
    let src = dir.path().join("test_sanitizers.c");
    let bin = dir.path().join("test_sanitizers");
    fs::write(&src, c_harness).unwrap();
    generate_script_headers(dir.path());

    let use_sanitizers = cc_supports_asan_ubsan(dir.path());
    if sanitizers_required() {
        assert!(
            use_sanitizers,
            "ASan/UBSan toolchain must be available (install libasan/libubsan or set PLEB_ALLOW_UNSANITIZED_C_TESTS=1)"
        );
    }

    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    let mut cc = std::process::Command::new("cc");
    cc.args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-pthread"]);
    if use_sanitizers {
        cc.args([
            "-fsanitize=address,undefined",
            "-fno-sanitize-recover=all",
            "-fno-omit-frame-pointer",
        ]);
    }
    let compile = cc
        .arg("-I")
        .arg(dir.path())
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("cc compiler must be available");
    assert!(
        compile.status.success(),
        "C ASan/UBSan harness failed to compile:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let mut run = std::process::Command::new(&bin);
    if use_sanitizers {
        run.env("UBSAN_OPTIONS", UBSAN_OPTIONS_VAL);
        if cfg!(target_os = "macos") {
            run.env("ASAN_OPTIONS", "detect_leaks=0");
        }
    }
    let out = run.output().expect("failed to run C ASan/UBSan harness");
    assert!(
        out.status.success(),
        "C ASan/UBSan harness failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cef_capability_marker_and_disk_cache_size_contract() {
    // 1. Clamping bounds prevent 0 (Chromium unbounded default) and huge values.
    assert_eq!(clamp_disk_cache_size_bytes(0), MIN_DISK_CACHE_SIZE_BYTES);
    assert_eq!(
        clamp_disk_cache_size_bytes(u64::MAX),
        MAX_DISK_CACHE_SIZE_BYTES
    );
    assert_eq!(
        clamp_disk_cache_size_bytes(32 * 1024 * 1024),
        32 * 1024 * 1024
    );

    // 2. Stale renderer lacking PLEB_RENDERER_LIFECYCLE is NOT misidentified as supporting
    //    lifecycle/cache budget, and fails closed with rebuild hint when custom budget or
    //    lifecycle capability is requested (with zero launches).
    let stale_dir = state_dir_with_cef();
    let stale_bin = stale_dir.path().join("cef/pleb-renderer");
    let stale_launch_log = stale_dir.path().join("stale-launches.log");
    write_executable(
        &stale_bin,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\necho launch >> {:?}\nexit 0\n",
            stale_launch_log
        ),
    );
    let stale_caps = probe_renderer_capabilities(&stale_bin).unwrap();
    assert_eq!(
        stale_caps,
        RendererCapabilities {
            protocol: Some(EXPECTED_PROTOCOL.to_string()),
            sandbox: Some(EXPECTED_SANDBOX_CAPABILITY.to_string()),
            policy: Some(EXPECTED_POLICY_REVISION.to_string()),
            lifecycle: None,
        }
    );
    assert!(!stale_caps.supports_lifecycle_and_cache_budget());
    assert!(matches!(
        probe_renderer_binary(&stale_bin),
        RendererProbe::ProtocolMismatch {
            found: Some(ref f),
            ..
        } if f.contains("legacy-lifecycle")
    ));

    let stale_with_budget = CefRenderer::new_direct(stale_dir.path().to_path_buf(), None, false)
        .with_disk_cache_size_bytes(32 * 1024 * 1024);
    assert!(!stale_with_budget.supports_lifecycle_and_cache_budget());
    let err = stale_with_budget
        .render(
            "https://mock.example/stale-budget",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>(), "got {err:?}");
    let msg = err.to_string();
    assert!(msg.contains(EXPECTED_LIFECYCLE_CAPABILITY), "{msg}");
    assert!(msg.contains("install-cef-"), "{msg}");
    assert!(
        !stale_launch_log.exists(),
        "stale renderer must never be launched when custom disk-cache-size is requested"
    );

    // 3. Mismatched lifecycle markers (including v1.0.0's lifecycle-v1) are rejected by probe and handshake.
    for old_lc in ["lifecycle-v0", "lifecycle-v1"] {
        let mismatch_bin = stale_dir.path().join("cef/mismatch-renderer");
        write_executable(
            &mismatch_bin,
            &format!(
                "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v2\n# PLEB_RENDERER_LIFECYCLE={old_lc}\nexit 0\n"
            ),
        );
        assert!(matches!(
            probe_renderer_binary(&mismatch_bin),
            RendererProbe::ProtocolMismatch {
                found: Some(ref f),
                ..
            } if f.contains(old_lc)
        ));
    }

    // 3b. Even if disk markers advertise lifecycle-v2, a handshake banner claiming lifecycle-v1 fails closed.
    let old_banner_dir = state_dir_with_cef();
    let old_banner_bin = old_banner_dir.path().join("cef/pleb-renderer");
    write_executable(
        &old_banner_bin,
        &format!(
            r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
sys.stdout.write(json.dumps({{
    "ready": True,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v2",
    "lifecycle_capability": "lifecycle-v1",
    "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}
}}) + "\n")
sys.stdout.flush()
sys.stdin.read()
"#,
            platform = expected_platform_sandbox(),
        ),
    );
    let r_old_lc = CefRenderer::new_direct(old_banner_dir.path().to_path_buf(), None, false);
    let err = r_old_lc
        .render(
            "https://mock.example/v1-banner",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>(), "got {err:?}");
    assert!(err.to_string().contains(EXPECTED_LIFECYCLE_CAPABILITY));

    // 4. Updated lifecycle-v2 renderer receives default 128 MiB and custom clamped --disk-cache-size.
    let updated_dir = state_dir_with_cef();
    let updated_bin = updated_dir.path().join("cef/pleb-renderer");
    let argv_log = updated_dir.path().join("argv.log");
    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys

with open({argv_log:?}, "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")

sys.stdout.write(json.dumps({{
    "ready": True,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v2",
    "lifecycle_capability": "lifecycle-v2",
    "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}},
    "error": None,
    "error_kind": None,
}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    html = b"<html><body><p>ok</p></body></html>"
    hdr = {{"status_code": 200, "final_url": req["url"], "html_bytes": len(html), "error": None}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
        argv_log = argv_log,
        platform = expected_platform_sandbox(),
    );
    write_executable(&updated_bin, &script);
    assert!(probe_renderer_capabilities(&updated_bin)
        .unwrap()
        .supports_lifecycle_and_cache_budget());

    let default_renderer = CefRenderer::new_direct(updated_dir.path().to_path_buf(), None, false);
    assert!(default_renderer.supports_lifecycle_and_cache_budget());
    assert_eq!(
        default_renderer.effective_disk_cache_size_bytes(),
        DEFAULT_DISK_CACHE_SIZE_BYTES
    );
    default_renderer
        .render(
            "https://mock.example/default-cache",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    drop(default_renderer);

    let custom_renderer = CefRenderer::new_direct(updated_dir.path().to_path_buf(), None, false)
        .with_disk_cache_size_bytes(32 * 1024 * 1024)
        .with_require_lifecycle_capability(true);
    custom_renderer
        .render(
            "https://mock.example/custom-cache",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    drop(custom_renderer);

    let argv_lines: Vec<Vec<String>> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(argv_lines.len(), 2);
    assert!(
        argv_lines[0]
            .iter()
            .any(|a| a == &format!("--disk-cache-size={DEFAULT_DISK_CACHE_SIZE_BYTES}")),
        "default launch missing 128 MiB disk-cache-size: {:?}",
        argv_lines[0]
    );
    assert!(
        argv_lines[1]
            .iter()
            .any(|a| a == "--disk-cache-size=33554432"),
        "custom launch missing 32 MiB disk-cache-size: {:?}",
        argv_lines[1]
    );

    // 5. Updated binary whose ready banner omits lifecycle_capability fails closed.
    let bad_banner_dir = state_dir_with_cef();
    let bad_banner_bin = bad_banner_dir.path().join("cef/pleb-renderer");
    write_executable(
        &bad_banner_bin,
        &format!(
            r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys
sys.stdout.write(json.dumps({{
    "ready": True,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v2",
    "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}
}}) + "\n")
sys.stdout.flush()
sys.stdin.read()
"#,
            platform = expected_platform_sandbox(),
        ),
    );
    let r_bad = CefRenderer::new_direct(bad_banner_dir.path().to_path_buf(), None, false);
    let err = r_bad
        .render(
            "https://mock.example/missing-lc-banner",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(err.is::<CefProtocolError>(), "got {err:?}");
    assert!(err.to_string().contains(EXPECTED_LIFECYCLE_CAPABILITY));
}

#[cfg(target_os = "linux")]
fn list_process_group_pids(pgid: i32) -> Vec<i32> {
    let mut pids = Vec::new();
    let entries = std::fs::read_dir("/proc").expect("/proc must be readable on Linux");
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let grp = unsafe { libc::getpgid(pid) };
        if grp == pgid {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(all(unix, not(target_os = "linux")))]
fn list_process_group_pids(pgid: i32) -> Vec<i32> {
    let output = std::process::Command::new("ps")
        .args(["-eo", "pid=,pgid="])
        .output()
        .expect("ps must be available");
    assert!(output.status.success(), "ps command failed");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid: i32 = parts.next()?.parse().ok()?;
            let grp: i32 = parts.next()?.parse().ok()?;
            (grp == pgid).then_some(pid)
        })
        .collect()
}

#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    if pgid > 1 {
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
#[test]
fn deterministic_owner_sigkill_native_c_watcher_leaves_zero_orphans() {
    // Compiles a native C mock renderer using the real cef/protocol.h lifecycle
    // machinery (FD closure + OS-native kqueue/pidfd parent watcher + interruptible
    // stdin reader + bounded hard-exit escalation) and verifies zero surviving
    // renderer/helper PIDs after owner SIGKILL across idle, leaked-pipe, mid-render,
    // and wedged-teardown modes.
    let mock_c = r#"
#ifdef __linux__
#define _GNU_SOURCE
#endif
#define PLEB_WITH_LIFECYCLE 1
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include "protocol.h"

int main(int argc, char* argv[]) {
    int grace_ms = 600;
    for (int i = 1; i < argc; i++) {
        if (strncmp(argv[i], "--grace-ms=", 11) == 0) {
            grace_ms = atoi(argv[i] + 11);
        }
    }

    pleb_close_inherited_fds();
    pleb_start_parent_watcher(grace_ms);
    if (pleb_parent_is_dead()) {
        pleb_stop_parent_watcher();
        return 0;
    }

    // Spawn a simulated Chromium helper child in the same process group.
    pid_t helper = fork();
    if (helper == 0) {
        for (;;) {
            sleep(30);
        }
        _exit(0);
    }

    PlebSandboxStatus sb = {0};
    sb.verified = 1;
    snprintf(sb.platform, sizeof(sb.platform), "mock_native");
    snprintf(sb.detail, sizeof(sb.detail), "helper=%d", (int)helper);
    pleb_write_ready_detailed(stdout, 1, &sb, NULL, NULL);

    PlebFdLineReader reader;
    pleb_fd_line_reader_init(&reader, STDIN_FILENO);
    char* line = NULL;
    int too_long = 0;
    while (!pleb_parent_is_dead() &&
           pleb_read_line_interruptible(
               &reader,
               pleb_parent_dead_notify_fd(),
               &line,
               PLEB_MAX_REQUEST_LINE_BYTES,
               &too_long)) {
        if (too_long) continue;
        if (strcmp(line, "midrender") == 0) {
            // Simulate render_url_v6 tick loop polling pleb_parent_is_dead().
            for (int i = 0; i < 600 && !pleb_parent_is_dead(); i++) {
                usleep(25000);
            }
        } else if (strcmp(line, "wedged") == 0) {
            // Simulate a wedged main thread stuck in cef_shutdown(); bounded
            // watcher grace escalation must hard-kill the process group.
            sleep(30);
        }
        free(line);
        line = NULL;
    }

    if (helper > 0) {
        kill(helper, SIGTERM);
        waitpid(helper, NULL, 0);
    }
    pleb_stop_parent_watcher();
    return 0;
}
"#;

    let dir = TempStateDir::new();
    let src = dir.path().join("mock_native_renderer.c");
    let bin = dir.path().join("mock_native_renderer");
    fs::write(&src, mock_c).unwrap();
    generate_script_headers(dir.path());

    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    let compile = std::process::Command::new("cc")
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg("-I")
        .arg(dir.path())
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("cc compiler must be available");
    assert!(
        compile.status.success(),
        "native mock renderer failed to compile:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let owner_driver = r#"
import json, os, subprocess, sys, time

bin_path = sys.argv[1]
mode = sys.argv[2]

# Pass an extra inherited pipe FD > 2 to verify startup FD hygiene closes it.
extra_r, extra_w = os.pipe()
os.set_inheritable(extra_w, True)

p = subprocess.Popen(
    [bin_path, "--grace-ms=500"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    pass_fds=(extra_w,),
    start_new_session=True,
)
os.close(extra_w)
banner_line = p.stdout.readline().decode("utf-8", "replace").strip()
os.set_blocking(extra_r, False)
try:
    fd_closed = (os.read(extra_r, 16) == b"")
except BlockingIOError:
    fd_closed = False
os.close(extra_r)

holder = None
if mode == "pipe_leak":
    holder = subprocess.Popen(["sleep", "30"], pass_fds=(p.stdin.fileno(),), start_new_session=True)
elif mode in ("midrender", "wedged"):
    p.stdin.write((mode + "\n").encode())
    p.stdin.flush()
    time.sleep(0.15)

print(json.dumps({
    "child_pid": p.pid,
    "holder_pid": holder.pid if holder else None,
    "fd_closed": fd_closed,
    "banner": json.loads(banner_line),
}), flush=True)
time.sleep(60)
"#;

    for mode in ["idle", "pipe_leak", "midrender", "wedged"] {
        let mut owner = std::process::Command::new("python3")
            .args(["-c", owner_driver, bin.to_str().unwrap(), mode])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("python3 must be available");

        let mut reader = std::io::BufReader::new(owner.stdout.take().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        let info: serde_json::Value =
            serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("{mode}: {e} ({line:?})"));
        assert_eq!(
            info["fd_closed"].as_bool(),
            Some(true),
            "{mode}: inherited FD > 2 was not closed at startup"
        );
        assert_eq!(
            info["banner"]["lifecycle_capability"].as_str(),
            Some(EXPECTED_LIFECYCLE_CAPABILITY),
            "{mode}: banner missing lifecycle_capability"
        );
        let child_pid = info["child_pid"].as_i64().unwrap() as i32;
        let holder_pid = info["holder_pid"].as_i64().map(|p| p as i32);

        let before = list_process_group_pids(child_pid);
        assert!(
            before.len() >= 2,
            "{mode}: expected renderer + helper PIDs in pgrp {child_pid}, found {before:?}"
        );

        // SIGKILL the owner immediately.
        let owner_pid = owner.id() as i32;
        unsafe {
            libc::kill(owner_pid, libc::SIGKILL);
        }
        let _ = owner.wait();

        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        let mut surviving = list_process_group_pids(child_pid);
        while !surviving.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            surviving = list_process_group_pids(child_pid);
        }

        if let Some(hpid) = holder_pid {
            unsafe {
                let _ = libc::kill(hpid, libc::SIGKILL);
            }
        }
        if !surviving.is_empty() {
            kill_process_group(child_pid);
        }
        assert!(
            surviving.is_empty(),
            "{mode}: surviving child/helper PIDs after owner SIGKILL: {surviving:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires staged v6-meta/lifecycle-v2 CEF renderer; run explicitly via --ignored"]
async fn live_cef_renderer_owner_sigkill_leaves_zero_orphans() {
    use tokio::net::TcpListener;

    let renderer_path = require_live_cef_renderer_path();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    // Hold accepted sockets open without replying so mid-render stays inside render_url_v6.
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            let _ = accepted_tx.send(());
            held.push(stream);
        }
    });

    let owner_driver = r#"
import json, os, subprocess, sys, time

bin_path, cache_dir, mode, port = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
extra_r, extra_w = os.pipe()
os.set_inheritable(extra_w, True)

p = subprocess.Popen(
    [bin_path, f"--cache-dir={cache_dir}", "--disk-cache-size=33554432"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    pass_fds=(extra_w,),
    start_new_session=True,
)
os.close(extra_w)
banner_line = p.stdout.readline().decode("utf-8", "replace").strip()
os.set_blocking(extra_r, False)
try:
    fd_closed = (os.read(extra_r, 16) == b"")
except BlockingIOError:
    fd_closed = False
os.close(extra_r)

holder = None
if mode == "pipe_leak":
    holder = subprocess.Popen(["sleep", "30"], pass_fds=(p.stdin.fileno(),), start_new_session=True)
elif mode == "midrender":
    req = json.dumps({"url": f"http://127.0.0.1:{port}/stall", "timeout_ms": 20000, "reveal": "none", "scroll": 0}) + "\n"
    p.stdin.write(req.encode())
    p.stdin.flush()

print(json.dumps({
    "child_pid": p.pid,
    "holder_pid": holder.pid if holder else None,
    "fd_closed": fd_closed,
    "banner": json.loads(banner_line),
}), flush=True)
time.sleep(60)
"#;

    for mode in ["idle", "midrender", "pipe_leak"] {
        let state = TempStateDir::new();
        let cache = state.path().join("cef-cache");
        fs::create_dir_all(&cache).unwrap();

        let mut owner = std::process::Command::new("python3")
            .args([
                "-c",
                owner_driver,
                renderer_path.to_str().unwrap(),
                cache.to_str().unwrap(),
                mode,
                &port.to_string(),
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("python3 must be available");

        let owner_stdout = owner.stdout.take().unwrap();
        let line = tokio::task::spawn_blocking(move || {
            let mut reader = std::io::BufReader::new(owner_stdout);
            let mut line = String::new();
            std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
            line
        })
        .await
        .unwrap();
        let info: serde_json::Value =
            serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("{mode}: {e} ({line:?})"));
        assert_eq!(info["banner"]["ready"].as_bool(), Some(true), "{mode}");
        assert_eq!(
            info["banner"]["lifecycle_capability"].as_str(),
            Some(EXPECTED_LIFECYCLE_CAPABILITY),
            "{mode}"
        );
        assert_eq!(
            info["fd_closed"].as_bool(),
            Some(true),
            "{mode}: live pleb-renderer must close inherited FDs > 2"
        );

        if mode == "midrender" {
            let accepted = tokio::time::timeout(Duration::from_secs(10), accepted_rx.recv())
                .await
                .expect("timed out waiting for live renderer to connect to stall server");
            assert!(
                accepted.is_some(),
                "stall server channel closed before accepting midrender request"
            );
        }

        let child_pid = info["child_pid"].as_i64().unwrap() as i32;
        let holder_pid = info["holder_pid"].as_i64().map(|p| p as i32);
        let before = list_process_group_pids(child_pid);
        assert!(
            before.len() >= 2,
            "{mode}: expected browser + Chromium helpers in pgrp {child_pid}, found {before:?}"
        );

        let owner_pid = owner.id() as i32;
        unsafe {
            libc::kill(owner_pid, libc::SIGKILL);
        }
        let _ = owner.wait();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut surviving = list_process_group_pids(child_pid);
        while !surviving.is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            surviving = list_process_group_pids(child_pid);
        }

        if let Some(hpid) = holder_pid {
            unsafe {
                let _ = libc::kill(hpid, libc::SIGKILL);
            }
        }
        if !surviving.is_empty() {
            kill_process_group(child_pid);
        }
        assert!(
            surviving.is_empty(),
            "{mode}: live CEF surviving PIDs after owner SIGKILL: {surviving:?}"
        );
    }

    server.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires staged v6-meta/lifecycle-v2 CEF renderer; run explicitly via --ignored"]
async fn live_cef_renderer_egress_v2_netlog_has_zero_unexpected_egress() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::process::CommandExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let renderer_path = require_live_cef_renderer_path();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let body = b"<!DOCTYPE html><html><head><title>NetLog</title></head><body><main><p>Zero egress probe ok.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    });

    let state = TempStateDir::new();
    let cache = state.path().join("cef-cache");
    fs::create_dir_all(&cache).unwrap();
    let netlog_path = state.path().join("netlog.json");
    let state_path = state.path().to_path_buf();
    let netlog_for_thread = netlog_path.clone();

    let result = tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(&renderer_path);
        cmd.process_group(0)
            .arg(format!("--cache-dir={}", cache.display()))
            .arg("--disk-cache-size=33554432")
            .arg(format!("--log-net-log={}", netlog_for_thread.display()))
            .env("PLEB_HOME", &state_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("failed to launch live pleb-renderer");
        let pgid = child.id() as i32;
        struct GroupGuard(Option<i32>);
        impl Drop for GroupGuard {
            fn drop(&mut self) {
                if let Some(pgid) = self.0.take() {
                    kill_process_group(pgid);
                }
            }
        }
        let mut guard = GroupGuard(Some(pgid));
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        let mut banner_line = String::new();
        stdout.read_line(&mut banner_line).unwrap();
        let banner: serde_json::Value = serde_json::from_str(banner_line.trim()).unwrap();
        assert_eq!(banner["ready"].as_bool(), Some(true), "{banner}");
        assert_eq!(
            banner["policy_revision"].as_str(),
            Some(EXPECTED_POLICY_REVISION)
        );
        assert_eq!(
            banner["lifecycle_capability"].as_str(),
            Some(EXPECTED_LIFECYCLE_CAPABILITY)
        );

        let req = serde_json::json!({
            "url": format!("http://{addr}/netlog"),
            "timeout_ms": 15000,
            "reveal": "none",
            "scroll": 0
        });
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();

        let mut hdr_line = String::new();
        stdout.read_line(&mut hdr_line).unwrap();
        let hdr: serde_json::Value = serde_json::from_str(hdr_line.trim()).unwrap();
        assert_eq!(hdr["status_code"].as_u64(), Some(200), "{hdr}");
        let html_bytes = hdr["html_bytes"].as_u64().unwrap() as usize;
        let mut html_buf = vec![0u8; html_bytes];
        stdout.read_exact(&mut html_buf).unwrap();
        assert!(String::from_utf8_lossy(&html_buf).contains("Zero egress probe ok."));

        drop(stdin);
        let status = child.wait().unwrap();
        guard.0 = None;
        assert!(
            status.success(),
            "live pleb-renderer exited abnormally: {status}"
        );
    })
    .await;
    server.abort();
    result.unwrap();

    let raw_netlog = fs::read_to_string(&netlog_path).expect("NetLog file must exist");
    let netlog: serde_json::Value =
        serde_json::from_str(&raw_netlog).expect("NetLog must be valid JSON after clean shutdown");
    let probe_url = format!("http://{addr}/netlog");
    verify_netlog_zero_unexpected_egress(&netlog, addr, &probe_url)
        .unwrap_or_else(|msg| panic!("{msg}"));
}

#[cfg(unix)]
fn verify_netlog_zero_unexpected_egress(
    netlog: &serde_json::Value,
    addr: std::net::SocketAddr,
    expected_probe_url: &str,
) -> Result<(), String> {
    let event_types = netlog["constants"]["logEventTypes"]
        .as_object()
        .ok_or_else(|| "NetLog missing constants.logEventTypes".to_string())?;
    let type_names: std::collections::HashMap<u64, &str> = event_types
        .iter()
        .filter_map(|(name, id)| Some((id.as_u64()?, name.as_str())))
        .collect();

    let events = netlog["events"]
        .as_array()
        .ok_or_else(|| "NetLog missing 'events' array".to_string())?;
    if events.is_empty() {
        return Err("NetLog 'events' array is empty (fail closed)".to_string());
    }

    let allowed_socket = addr.to_string();
    let allowed_ip = addr.ip().to_string();
    let allowed_origin = format!("http://{addr}");
    let allowed_origin_slash = format!("{allowed_origin}/");
    let mut unexpected = Vec::new();
    let mut saw_probe_url = false;
    for ev in events {
        let Some(ty_id) = ev.get("type").and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(name) = type_names.get(&ty_id).copied() else {
            continue;
        };
        if matches!(
            name,
            "HOST_RESOLVER_MANAGER_REQUEST"
                | "HOST_RESOLVER_IMPL_JOB"
                | "TCP_CONNECT"
                | "QUIC_SESSION"
                | "URL_REQUEST_START_JOB"
        ) {
            let params = &ev["params"];
            if let Some(host) = params.get("host").and_then(|v| v.as_str()) {
                // Chromium can record the fixture as an origin, a socket or a bare IP.
                let is_allowed_host = host == allowed_origin
                    || host == allowed_socket
                    || host == allowed_ip
                    || matches!(host, "http://127.0.0.1:0" | "127.0.0.1:0");
                if !is_allowed_host {
                    unexpected.push(format!("{name}: host={host}"));
                }
            }
            if let Some(url) = params.get("url").and_then(|v| v.as_str()) {
                if url == expected_probe_url {
                    saw_probe_url = true;
                }
                if (url.starts_with("http://") || url.starts_with("https://"))
                    && url != allowed_origin
                    && !url.starts_with(&allowed_origin_slash)
                    && url != "http://127.0.0.1:0"
                    && !url.starts_with("http://127.0.0.1:0/")
                {
                    unexpected.push(format!("{name}: url={url}"));
                }
            }
        }
    }
    if !unexpected.is_empty() {
        return Err(format!(
            "egress-v2 NetLog observed unexpected external network activity: {unexpected:?}"
        ));
    }
    if !saw_probe_url {
        return Err(format!(
            "egress-v2 NetLog did not contain expected probe URL event {expected_probe_url}"
        ));
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w2b_direct_mode_leases_disjoint_cef_cache_slots_and_releases_on_drop() {
    let dir = state_dir_with_cef();
    let renderer_bin = dir.path().join("cef/pleb-renderer");
    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v2
# PLEB_RENDERER_LIFECYCLE=lifecycle-v2
import json, sys

cache_dir = ""
for arg in sys.argv[1:]:
    if arg.startswith("--cache-dir="):
        cache_dir = arg[len("--cache-dir="):]

sys.stdout.write(json.dumps({{
    "ready": True,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v2",
    "lifecycle_capability": "lifecycle-v2",
    "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}},
    "error": None,
    "error_kind": None,
}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    html = cache_dir.encode("utf-8")
    hdr = {{"status_code": 200, "final_url": req["url"], "html_bytes": len(html), "error": None}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
        platform = expected_platform_sandbox(),
    );
    write_executable(&renderer_bin, &script);

    // Hold slot-0 lock externally before spawning renderer 1 to prove direct mode
    // skips externally occupied slots without collision.
    let slot0_dir = dir.path().join("cef-cache/direct/slot-0");
    fs::create_dir_all(&slot0_dir).unwrap();
    let ext_lock =
        pleb::fs_private::try_acquire_private_lock(&slot0_dir.join(".pleb-cef-slot.lock"))
            .unwrap()
            .expect("slot-0 lock must be free initially");

    let r1 = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);
    let r2 = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);

    let res1 = r1
        .render(
            "https://mock.example/direct-1",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let res2 = r2
        .render(
            "https://mock.example/direct-2",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert!(
        res1.html.ends_with("/cef-cache/direct/slot-1"),
        "expected r1 to skip locked slot-0 and lease slot-1, got {}",
        res1.html
    );
    assert!(
        res2.html.ends_with("/cef-cache/direct/slot-2"),
        "expected r2 to lease disjoint slot-2 while r1 holds slot-1, got {}",
        res2.html
    );
    assert!(Path::new(&res1.html).join("CACHEDIR.TAG").is_file());
    assert!(Path::new(&res2.html).join("CACHEDIR.TAG").is_file());

    // Dropping external lock releases slot-0 so a new direct renderer claims it while
    // r1 and r2 still hold slot-1 and slot-2.
    drop(ext_lock);
    let r3 = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);
    let res3 = r3
        .render(
            "https://mock.example/direct-3",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(
        res3.html.ends_with("/cef-cache/direct/slot-0"),
        "expected r3 to reclaim released slot-0, got {}",
        res3.html
    );

    // Dropping r1 releases slot-1 strictly after child exit so r4 reclaims slot-1.
    drop(r1);
    let r4 = CefRenderer::new_direct(dir.path().to_path_buf(), None, false);
    let res4 = r4
        .render(
            "https://mock.example/direct-4",
            &CefRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(
        res4.html.ends_with("/cef-cache/direct/slot-1"),
        "expected r4 to reclaim slot-1 after r1 drop, got {}",
        res4.html
    );

    drop(r2);
    drop(r3);
    drop(r4);
}

#[cfg(unix)]
#[test]
fn netlog_verifier_fails_closed_on_missing_empty_or_unobserved_probe() {
    let addr: std::net::SocketAddr = "127.0.0.1:45678".parse().unwrap();
    let probe = "http://127.0.0.1:45678/netlog";

    let missing_events = serde_json::json!({
        "constants": { "logEventTypes": { "URL_REQUEST_START_JOB": 1 } }
    });
    assert!(verify_netlog_zero_unexpected_egress(&missing_events, addr, probe).is_err());

    let empty_events = serde_json::json!({
        "constants": { "logEventTypes": { "URL_REQUEST_START_JOB": 1 } },
        "events": []
    });
    assert!(verify_netlog_zero_unexpected_egress(&empty_events, addr, probe).is_err());

    let missing_probe = serde_json::json!({
        "constants": { "logEventTypes": { "URL_REQUEST_START_JOB": 1 } },
        "events": [{ "type": 1, "params": { "url": "http://127.0.0.1:0/" } }]
    });
    assert!(verify_netlog_zero_unexpected_egress(&missing_probe, addr, probe).is_err());

    let unexpected_host = serde_json::json!({
        "constants": { "logEventTypes": { "URL_REQUEST_START_JOB": 1, "HOST_RESOLVER_MANAGER_REQUEST": 2 } },
        "events": [
            { "type": 1, "params": { "url": probe } },
            { "type": 2, "params": { "host": "telemetry.evil.example:443" } }
        ]
    });
    assert!(verify_netlog_zero_unexpected_egress(&unexpected_host, addr, probe).is_err());

    let valid = serde_json::json!({
        "constants": { "logEventTypes": { "URL_REQUEST_START_JOB": 1 } },
        "events": [{ "type": 1, "params": { "url": probe } }]
    });
    assert!(verify_netlog_zero_unexpected_egress(&valid, addr, probe).is_ok());

    let mut resolver = unexpected_host;
    for host in [
        "http://127.0.0.1:45679",
        "127.0.0.1:45679",
        "http://127.0.0.1:45678@other.example",
        "https://127.0.0.1:45678",
        "127.0.0.1:45678.other.example",
    ] {
        resolver["events"][1]["params"]["host"] = host.into();
        assert!(
            verify_netlog_zero_unexpected_egress(&resolver, addr, probe).is_err(),
            "accepted unrelated resolver host {host}"
        );
    }
    for host in ["http://127.0.0.1:45678", "127.0.0.1:45678", "127.0.0.1"] {
        resolver["events"][1]["params"]["host"] = host.into();
        verify_netlog_zero_unexpected_egress(&resolver, addr, probe).unwrap();
    }
}

#[test]
fn egress_check_python_parsers_fail_closed_on_zero_tests_and_empty_nft() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = r#"
import sys
from pathlib import Path
sys.path.insert(0, str(Path(sys.argv[1]) / "bench/eval_e6"))
import egress_check

zero_res = egress_check.evaluate_cargo_test_result(
    0,
    "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
    target="transport_tests",
    test_name="missing",
    stratum="cdp",
    case_id="zero_case",
)
assert zero_res["status"] == "fail", zero_res

empty_res = egress_check.evaluate_cargo_test_result(
    0,
    "",
    target="transport_tests",
    test_name="empty",
    stratum="cdp",
    case_id="empty_case",
)
assert empty_res["status"] == "fail", empty_res

ignored_expected = egress_check.evaluate_cargo_test_result(
    0,
    "running 1 test\ntest live ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n",
    expect_ignored=True,
    target="cef_protocol_tests",
    test_name="live",
    stratum="cef",
    case_id="ignored_case",
)
assert ignored_expected["status"] == "fail", ignored_expected

ignored_unrequested = egress_check.evaluate_cargo_test_result(
    0,
    "running 1 test\ntest live ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n",
    expect_ignored=False,
    target="cef_protocol_tests",
    test_name="live",
    stratum="cef",
    case_id="ignored_unknown",
)
assert ignored_unrequested["status"] == "unknown", ignored_unrequested

pass_res = egress_check.evaluate_cargo_test_result(
    0,
    "running 1 test\ntest cdp::ok ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
    target="transport_tests",
    test_name="cdp::ok",
    stratum="cdp",
    case_id="pass_case",
)
assert pass_res["status"] == "pass", pass_res

for bad_nft in ["", "table inet pleb_egress { chain out { oif lo accept } }", "oif != lo counter packets 0 bytes 0 drop"]:
    try:
        egress_check.parse_nft_counters(bad_nft)
        raise AssertionError(f"expected ValueError for {bad_nft!r}")
    except ValueError:
        pass

loopback = "oif lo counter packets 1 bytes 60 accept\n"
assert egress_check.parse_nft_counters(loopback + "oif != lo counter packets 0 bytes 0 drop") == (1, 0)
assert egress_check.parse_nft_counters(loopback + "oif != lo counter packets 3 bytes 180 drop") == (1, 3)

src = (Path(sys.argv[1]) / "bench/eval_e6/egress_check.py").read_text(encoding="utf-8")
assert '"cdp::passive_attach_enforces_outbound_rpc_allowlist_and_ignores_fetch_pause_events"' in src
assert '"cdp::cdp_fetch_interception_blocks_ssrf_and_self_ssrf_and_wss_local_targets"' in src
print("ok")
"#;
    let out = std::process::Command::new("python3")
        .args(["-c", script, repo_root.to_str().unwrap()])
        .output()
        .expect("python3 must be available");
    assert!(
        out.status.success(),
        "egress_check.py parser unit test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn sanitizer_negative_probe_aborts_on_ub_and_oob() {
    let dir = TempStateDir::new();
    let use_sanitizers = cc_supports_asan_ubsan(dir.path());
    if sanitizers_required() {
        assert!(
            use_sanitizers,
            "ASan/UBSan toolchain must be available for negative sanitizer probe"
        );
    }
    if !use_sanitizers {
        return;
    }

    let cases = [
        (
            "ub_probe",
            "#include <limits.h>\nint main(void){ volatile int x = INT_MAX; return (x + 1) == 0; }\n",
        ),
        (
            "oob_probe",
            "#include <stdlib.h>\nint main(void){ char* p = (char*)malloc(4); p[4] = 'x'; int r = p[4]; free(p); return r; }\n",
        ),
    ];
    for (name, src_code) in cases {
        let src = dir.path().join(format!("{name}.c"));
        let bin = dir.path().join(name);
        fs::write(&src, src_code).unwrap();
        let compile = std::process::Command::new("cc")
            .args([
                "-std=c99",
                "-O1",
                "-fsanitize=address,undefined",
                "-fno-sanitize-recover=all",
                "-fno-omit-frame-pointer",
            ])
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .output()
            .unwrap();
        assert!(
            compile.status.success(),
            "{name} compile failed:\n{}",
            String::from_utf8_lossy(&compile.stderr)
        );
        let mut run = std::process::Command::new(&bin);
        run.env("UBSAN_OPTIONS", UBSAN_OPTIONS_VAL);
        if cfg!(target_os = "macos") {
            run.env("ASAN_OPTIONS", "detect_leaks=0");
        }
        let out = run.output().unwrap();
        assert!(
            !out.status.success(),
            "{name} unexpectedly succeeded under ASan/UBSan (-fno-sanitize-recover=all)"
        );
    }
}

#[cfg(unix)]
#[test]
fn renderer_core_concurrency_bounds_and_headers_pass_asan_ubsan_and_tsan() {
    let dir = TempStateDir::new();
    generate_script_headers(dir.path());

    // Minimal CEF C API stubs so tests exercise the real cef/renderer_core.h directly.
    let inc_dir = dir.path().join("include/capi");
    fs::create_dir_all(&inc_dir).unwrap();
    let stub_defs = r#"
#ifndef PLEB_CEF_STUB_DEFS_H
#define PLEB_CEF_STUB_DEFS_H
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define CEF_CALLBACK

typedef struct {
    unsigned short* str;
    size_t length;
    void (*dtor)(unsigned short*);
} cef_string_t;
typedef cef_string_t* cef_string_userfree_t;
typedef struct {
    char* str;
    size_t length;
    void (*dtor)(char*);
} cef_string_utf8_t;

typedef struct _cef_base_ref_counted_t {
    size_t size;
    void (CEF_CALLBACK* add_ref)(struct _cef_base_ref_counted_t* self);
    int (CEF_CALLBACK* release)(struct _cef_base_ref_counted_t* self);
    int (CEF_CALLBACK* has_one_ref)(struct _cef_base_ref_counted_t* self);
    int (CEF_CALLBACK* has_at_least_one_ref)(struct _cef_base_ref_counted_t* self);
} cef_base_ref_counted_t;

typedef int cef_log_severity_t;
typedef int cef_transition_type_t;
typedef int cef_errorcode_t;
typedef int cef_paint_element_type_t;
typedef enum { RT_MAIN_FRAME = 0, RT_SCRIPT = 2, RT_SUB_RESOURCE = 6, RT_XHR = 13 } cef_resource_type_t;
typedef enum { RV_CANCEL = 0, RV_CONTINUE = 1, RV_CONTINUE_ASYNC = 2 } cef_return_value_t;
typedef enum { UR_SUCCESS = 1 } cef_urlrequest_status_t;
typedef int cef_termination_status_t;
typedef enum { PID_RENDERER = 1 } cef_process_id_t;

typedef struct { int x, y, width, height; } cef_rect_t;
typedef struct { int dummy; } cef_screen_info_t;

static _Atomic int g_stub_utf8_conv_calls = 0;

static inline int cef_string_utf8_to_utf16(const char* src, size_t len, cef_string_t* out) {
    if (!out) return 0;
    unsigned short* buf = (unsigned short*)malloc((len + 1) * sizeof(unsigned short));
    if (!buf) return 0;
    for (size_t i = 0; i < len; i++) buf[i] = (unsigned char)src[i];
    buf[len] = 0;
    out->str = buf;
    out->length = len;
    out->dtor = NULL;
    return 1;
}
static inline int cef_string_utf16_to_utf8(const unsigned short* src, size_t len, cef_string_utf8_t* out) {
    atomic_fetch_add_explicit(&g_stub_utf8_conv_calls, 1, memory_order_relaxed);
    if (!out) return 0;
    char* buf = (char*)malloc(len + 1);
    if (!buf) return 0;
    for (size_t i = 0; i < len; i++) buf[i] = (char)(src[i] & 0x7f);
    buf[len] = '\0';
    out->str = buf;
    out->length = len;
    out->dtor = NULL;
    return 1;
}
static inline void cef_string_clear(cef_string_t* s) {
    if (s && s->str) free(s->str);
    if (s) { s->str = NULL; s->length = 0; }
}
static inline void cef_string_utf8_clear(cef_string_utf8_t* s) {
    if (s && s->str) free(s->str);
    if (s) { s->str = NULL; s->length = 0; }
}
static inline int cef_string_from_utf8(const char* src, size_t len, cef_string_t* out) {
    cef_string_clear(out);
    return cef_string_utf8_to_utf16(src, len, out);
}
// Inject only the result of the CEF call. The live loopback fixture above
// checks how the linked Chromium version actually serializes these URLs.
typedef struct { size_t size; cef_string_t spec; } cef_urlparts_t;
static const char* stub_created_url = NULL;
static inline int cef_create_url(const cef_urlparts_t* parts, cef_string_t* out) {
    if (parts->size != sizeof(*parts) || !parts->spec.length || !stub_created_url) return 0;
    return cef_string_utf8_to_utf16(stub_created_url, strlen(stub_created_url), out);
}

static inline void cef_string_userfree_free(cef_string_userfree_t s) {
    if (!s) return;
    cef_string_clear(s);
    free(s);
}

typedef struct _cef_callback_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* cont)(struct _cef_callback_t* self);
    void (CEF_CALLBACK* cancel)(struct _cef_callback_t* self);
} cef_callback_t;

typedef struct _cef_request_t {
    cef_base_ref_counted_t base;
    uint64_t (CEF_CALLBACK* get_identifier)(struct _cef_request_t* self);
    cef_resource_type_t (CEF_CALLBACK* get_resource_type)(struct _cef_request_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_url)(struct _cef_request_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_method)(struct _cef_request_t* self);
} cef_request_t;

typedef struct _cef_string_multimap_t {
    const char* keys[16];
    const char* values[16];
    size_t count;
} FakeHeaderMap;
typedef FakeHeaderMap* cef_string_multimap_t;
static inline cef_string_multimap_t cef_string_multimap_alloc(void) {
    return (cef_string_multimap_t)calloc(1, sizeof(FakeHeaderMap));
}
static inline size_t cef_string_multimap_size(cef_string_multimap_t map) {
    return map ? map->count : 0;
}
static inline int cef_string_multimap_key(cef_string_multimap_t map, size_t idx, cef_string_t* out) {
    if (!map || idx >= map->count || !out || !map->keys[idx]) return 0;
    return cef_string_utf8_to_utf16(map->keys[idx], strlen(map->keys[idx]), out);
}
static inline int cef_string_multimap_value(cef_string_multimap_t map, size_t idx, cef_string_t* out) {
    if (!map || idx >= map->count || !out || !map->values[idx]) return 0;
    return cef_string_utf8_to_utf16(map->values[idx], strlen(map->values[idx]), out);
}
static inline void cef_string_multimap_free(cef_string_multimap_t map) {
    free(map);
}

typedef struct _cef_response_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* get_status)(struct _cef_response_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_mime_type)(struct _cef_response_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_url)(struct _cef_response_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_header_by_name)(struct _cef_response_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* get_header_map)(struct _cef_response_t* self, cef_string_multimap_t headerMap);
} cef_response_t;

typedef struct _cef_frame_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* is_main)(struct _cef_frame_t* self);
    void (CEF_CALLBACK* execute_java_script)(struct _cef_frame_t* self, const cef_string_t* code, const cef_string_t* url, int line);
    cef_string_userfree_t (CEF_CALLBACK* get_url)(struct _cef_frame_t* self);
    void (CEF_CALLBACK* load_url)(struct _cef_frame_t* self, const cef_string_t* url);
    void (CEF_CALLBACK* send_process_message)(struct _cef_frame_t* self, cef_process_id_t target, void* msg);
} cef_frame_t;

typedef struct _cef_browser_host_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* close_browser)(struct _cef_browser_host_t* self, int force);
} cef_browser_host_t;

typedef struct _cef_browser_t {
    cef_base_ref_counted_t base;
    cef_frame_t* (CEF_CALLBACK* get_main_frame)(struct _cef_browser_t* self);
    void (CEF_CALLBACK* stop_load)(struct _cef_browser_t* self);
    int (CEF_CALLBACK* is_loading)(struct _cef_browser_t* self);
    cef_browser_host_t* (CEF_CALLBACK* get_host)(struct _cef_browser_t* self);
} cef_browser_t;

typedef struct _cef_value_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* set_bool)(struct _cef_value_t* self, int v);
    int (CEF_CALLBACK* set_int)(struct _cef_value_t* self, int v);
} cef_value_t;

typedef struct _cef_preference_manager_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* can_set_preference)(struct _cef_preference_manager_t* self, const cef_string_t* name);
    int (CEF_CALLBACK* set_preference)(struct _cef_preference_manager_t* self, const cef_string_t* name, cef_value_t* value, cef_string_t* err);
} cef_preference_manager_t;

typedef struct _cef_request_context_t {
    cef_preference_manager_t base;
} cef_request_context_t;

typedef struct _cef_list_value_t {
    cef_base_ref_counted_t base;
    size_t (CEF_CALLBACK* get_size)(struct _cef_list_value_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_string)(struct _cef_list_value_t* self, size_t idx);
    int (CEF_CALLBACK* get_int)(struct _cef_list_value_t* self, size_t idx);
    int (CEF_CALLBACK* set_string)(struct _cef_list_value_t* self, size_t idx, const cef_string_t* val);
} cef_list_value_t;

typedef struct _cef_process_message_t {
    cef_base_ref_counted_t base;
    cef_string_userfree_t (CEF_CALLBACK* get_name)(struct _cef_process_message_t* self);
    cef_list_value_t* (CEF_CALLBACK* get_argument_list)(struct _cef_process_message_t* self);
} cef_process_message_t;

typedef struct _cef_command_line_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* is_valid)(struct _cef_command_line_t* self);
    int (CEF_CALLBACK* has_switch)(struct _cef_command_line_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* append_switch)(struct _cef_command_line_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* append_switch_with_value)(struct _cef_command_line_t* self, const cef_string_t* name, const cef_string_t* val);
    cef_string_userfree_t (CEF_CALLBACK* get_switch_value)(struct _cef_command_line_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* remove_switch)(struct _cef_command_line_t* self, const cef_string_t* name);
} cef_command_line_t;

typedef struct _cef_display_handler_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* on_console_message)(struct _cef_display_handler_t*, cef_browser_t*, cef_log_severity_t, const cef_string_t*, const cef_string_t*, int);
} cef_display_handler_t;

typedef struct _cef_load_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_loading_state_change)(struct _cef_load_handler_t*, cef_browser_t*, int, int, int);
    void (CEF_CALLBACK* on_load_start)(struct _cef_load_handler_t*, cef_browser_t*, cef_frame_t*, cef_transition_type_t);
    void (CEF_CALLBACK* on_load_end)(struct _cef_load_handler_t*, cef_browser_t*, cef_frame_t*, int);
    void (CEF_CALLBACK* on_load_error)(struct _cef_load_handler_t*, cef_browser_t*, cef_frame_t*, cef_errorcode_t, const cef_string_t*, const cef_string_t*);
} cef_load_handler_t;

typedef struct _cef_render_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* get_view_rect)(struct _cef_render_handler_t*, cef_browser_t*, cef_rect_t*);
    void (CEF_CALLBACK* on_paint)(struct _cef_render_handler_t*, cef_browser_t*, cef_paint_element_type_t, size_t, const cef_rect_t*, const void*, int, int);
    int (CEF_CALLBACK* get_screen_info)(struct _cef_render_handler_t*, cef_browser_t*, cef_screen_info_t*);
} cef_render_handler_t;

typedef struct _cef_life_span_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_after_created)(struct _cef_life_span_handler_t*, cef_browser_t*);
    int (CEF_CALLBACK* do_close)(struct _cef_life_span_handler_t*, cef_browser_t*);
    void (CEF_CALLBACK* on_before_close)(struct _cef_life_span_handler_t*, cef_browser_t*);
} cef_life_span_handler_t;

typedef struct _cef_resource_request_handler_t {
    cef_base_ref_counted_t base;
    cef_return_value_t (CEF_CALLBACK* on_before_resource_load)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_callback_t*);
    void (CEF_CALLBACK* on_resource_redirect)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_response_t*, cef_string_t*);
    int (CEF_CALLBACK* on_resource_response)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_response_t*);
    void (CEF_CALLBACK* on_resource_load_complete)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_response_t*, cef_urlrequest_status_t, int64_t);
} cef_resource_request_handler_t;

typedef struct _cef_request_handler_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* on_before_browse)(struct _cef_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, int, int);
    cef_resource_request_handler_t* (CEF_CALLBACK* get_resource_request_handler)(struct _cef_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, int, int, const cef_string_t*, int*);
    void (CEF_CALLBACK* on_render_process_terminated)(struct _cef_request_handler_t*, cef_browser_t*, cef_termination_status_t, int, const cef_string_t*);
} cef_request_handler_t;

typedef struct _cef_client_t {
    cef_base_ref_counted_t base;
    cef_life_span_handler_t* (CEF_CALLBACK* get_life_span_handler)(struct _cef_client_t*);
    cef_load_handler_t* (CEF_CALLBACK* get_load_handler)(struct _cef_client_t*);
    cef_render_handler_t* (CEF_CALLBACK* get_render_handler)(struct _cef_client_t*);
    cef_display_handler_t* (CEF_CALLBACK* get_display_handler)(struct _cef_client_t*);
    cef_request_handler_t* (CEF_CALLBACK* get_request_handler)(struct _cef_client_t*);
    int (CEF_CALLBACK* on_process_message_received)(struct _cef_client_t*, cef_browser_t*, cef_frame_t*, cef_process_id_t, cef_process_message_t*);
} cef_client_t;

typedef struct _cef_browser_process_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_context_initialized)(struct _cef_browser_process_handler_t*);
    void (CEF_CALLBACK* on_before_child_process_launch)(struct _cef_browser_process_handler_t*, cef_command_line_t*);
} cef_browser_process_handler_t;

typedef struct _cef_app_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_before_command_line_processing)(struct _cef_app_t*, const cef_string_t*, cef_command_line_t*);
    cef_browser_process_handler_t* (CEF_CALLBACK* get_browser_process_handler)(struct _cef_app_t*);
} cef_app_t;

static inline void cef_do_message_loop_work(void) {}
static inline void cef_shutdown(void) {}
static inline cef_value_t* cef_value_create(void) { return NULL; }
static inline cef_preference_manager_t* cef_preference_manager_get_global(void) { return NULL; }
static inline cef_request_context_t* cef_request_context_get_global_context(void) { return NULL; }
static inline cef_process_message_t* cef_process_message_create(const cef_string_t* n) { (void)n; return NULL; }

#endif
"#;
    fs::write(dir.path().join("include/cef_stub_defs.h"), stub_defs).unwrap();
    for hdr in [
        "cef_app_capi.h",
        "cef_browser_capi.h",
        "cef_browser_process_handler_capi.h",
        "cef_client_capi.h",
        "cef_command_line_capi.h",
        "cef_display_handler_capi.h",
        "cef_frame_capi.h",
        "cef_life_span_handler_capi.h",
        "cef_load_handler_capi.h",
        "cef_parser_capi.h",
        "cef_preference_capi.h",
        "cef_process_message_capi.h",
        "cef_render_handler_capi.h",
        "cef_request_context_capi.h",
        "cef_request_handler_capi.h",
        "cef_resource_request_handler_capi.h",
        "cef_values_capi.h",
    ] {
        fs::write(inc_dir.join(hdr), "#include \"../cef_stub_defs.h\"\n").unwrap();
    }
    fs::write(dir.path().join("include/cef_api_hash.h"), "\n").unwrap();

    let c_harness = r#"
// Match renderer_linux.c so glibc declares syscall, usleep and realpath.
#if defined(__linux__) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <netdb.h>

// Keep the real async lookup and callback lifecycle, but no test navigation
// may send a DNS request. Only numeric answers are used in this harness.
static int test_numeric_addrinfo(
    const char* node, const char* service, const struct addrinfo* hints, struct addrinfo** out) {
    struct addrinfo numeric = *hints;
    numeric.ai_flags |= AI_NUMERICHOST;
    return getaddrinfo(node, service, &numeric, out);
}
#define getaddrinfo test_numeric_addrinfo
#include "renderer_core.h"
#undef getaddrinfo

typedef struct {
    cef_request_t req;
    uint64_t id;
    cef_resource_type_t rt;
    const char* url;
    const char* method;
} FakeReq;

typedef struct {
    cef_response_t resp;
    int status;
    const char* mime;
    const char* url;
    const char* server;
    const char* cf_mitigated;
    const char* waf_action;
    const char* retry_after;
    const char* hdr_keys[16];
    const char* hdr_vals[16];
    size_t hdr_count;
} FakeResp;

static cef_string_userfree_t make_u16(const char* s) {
    if (!s) return NULL;
    cef_string_t* out = (cef_string_t*)calloc(1, sizeof(cef_string_t));
    if (!out) return NULL;
    cef_string_utf8_to_utf16(s, strlen(s), out);
    return out;
}
static uint64_t fake_req_id(cef_request_t* s) { return ((FakeReq*)s)->id; }
static cef_resource_type_t fake_req_rt(cef_request_t* s) { return ((FakeReq*)s)->rt; }
static cef_string_userfree_t fake_req_url(cef_request_t* s) { return make_u16(((FakeReq*)s)->url); }
static cef_string_userfree_t fake_req_method(cef_request_t* s) { return make_u16(((FakeReq*)s)->method); }
static int fake_resp_status(cef_response_t* s) { return ((FakeResp*)s)->status; }
static cef_string_userfree_t fake_resp_mime(cef_response_t* s) { return make_u16(((FakeResp*)s)->mime); }
static cef_string_userfree_t fake_resp_url(cef_response_t* s) { return make_u16(((FakeResp*)s)->url); }
static cef_string_userfree_t fake_resp_hdr(cef_response_t* s, const cef_string_t* name) {
    FakeResp* r = (FakeResp*)s;
    cef_string_utf8_t u8 = {0};
    cef_string_utf16_to_utf8(name->str, name->length, &u8);
    const char* val = NULL;
    if (pleb_ascii_streq_ci(u8.str, "server")) val = r->server;
    else if (pleb_ascii_streq_ci(u8.str, "cf-mitigated")) val = r->cf_mitigated;
    else if (pleb_ascii_streq_ci(u8.str, "x-amzn-waf-action")) val = r->waf_action;
    else if (pleb_ascii_streq_ci(u8.str, "retry-after")) val = r->retry_after;
    cef_string_utf8_clear(&u8);
    return make_u16(val);
}

static void fake_resp_header_map(cef_response_t* s, cef_string_multimap_t map) {
    FakeResp* r = (FakeResp*)s;
    if (!map) return;
    map->count = r->hdr_count;
    for (size_t i = 0; i < r->hdr_count && i < 16; i++) {
        map->keys[i] = r->hdr_keys[i];
        map->values[i] = r->hdr_vals[i];
    }
}

static void init_fake_req(FakeReq* fr, uint64_t id, cef_resource_type_t rt, const char* url) {
    memset(fr, 0, sizeof(*fr));
    fr->req.get_identifier = fake_req_id;
    fr->req.get_resource_type = fake_req_rt;
    fr->req.get_url = fake_req_url;
    fr->req.get_method = fake_req_method;
    fr->id = id;
    fr->rt = rt;
    fr->url = url;
    fr->method = "GET";
}
static void init_fake_resp(FakeResp* fp, int status, const char* mime, const char* url) {
    memset(fp, 0, sizeof(*fp));
    fp->resp.get_status = fake_resp_status;
    fp->resp.get_mime_type = fake_resp_mime;
    fp->resp.get_url = fake_resp_url;
    fp->resp.get_header_by_name = fake_resp_hdr;
    fp->resp.get_header_map = fake_resp_header_map;
    fp->status = status;
    fp->mime = mime;
    fp->url = url;
}

typedef struct {
    unsigned long gen;
    int iters;
} RaceArgs;

static _Atomic int g_race_workers_started = 0;
static _Atomic int g_race_workers_done = 0;

static void* dns_refuse_worker(void* arg) {
    RaceArgs* a = (RaceArgs*)arg;
    atomic_fetch_add_explicit(&g_race_workers_started, 1, memory_order_release);
    for (int i = 0; i < a->iters; i++) {
        pleb_lookup_refused("evil.example", a->gen);
    }
    atomic_fetch_add_explicit(&g_race_workers_done, 1, memory_order_release);
    return NULL;
}

static void* io_abort_worker(void* arg) {
    RaceArgs* a = (RaceArgs*)arg;
    atomic_fetch_add_explicit(&g_race_workers_started, 1, memory_order_release);
    for (int i = 0; i < a->iters; i++) {
        pleb_record_blocked_redirect(a->gen, "io abort");
    }
    atomic_fetch_add_explicit(&g_race_workers_done, 1, memory_order_release);
    return NULL;
}

static void test_conc_1_and_2(void) {
    char err[256] = {0};
    // pleb-conc-2: stale DNS refusal for render A must not abort render B.
    assert(pleb_set_active_request_origin("https://render-a.example/", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long gen_a = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    atomic_store_explicit(&g_session.nav.load_done, 0, memory_order_release);
    atomic_store_explicit(&g_session.nav.source_done, 0, memory_order_release);

    assert(pleb_set_active_request_origin("https://render-b.example/", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long gen_b = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    assert(gen_b > gen_a);

    pleb_lookup_refused("evil.example", gen_a);
    assert(pleb_check_blocked_redirect(err, sizeof(err)) == 0);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 0);

    // Current-generation refusal does abort render B.
    pleb_lookup_refused("evil.example", gen_b);
    assert(pleb_check_blocked_redirect(err, sizeof(err)) == 1);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 1);

    // pleb-conc-1: concurrent DNS rejection + IO abort + UI poll loop (verified under TSan).
    assert(pleb_set_active_request_origin("https://race.example/", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long race_gen = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    atomic_store_explicit(&g_session.nav.load_done, 0, memory_order_release);
    atomic_store_explicit(&g_session.nav.source_done, 0, memory_order_release);
    atomic_store_explicit(&g_race_workers_started, 0, memory_order_release);
    atomic_store_explicit(&g_race_workers_done, 0, memory_order_release);

    RaceArgs args = { race_gen, 200 };
    pthread_t t1, t2;
    assert(pthread_create(&t1, NULL, dns_refuse_worker, &args) == 0);
    assert(pthread_create(&t2, NULL, io_abort_worker, &args) == 0);
    while (atomic_load_explicit(&g_race_workers_started, memory_order_acquire) < 2) {
        usleep(100);
    }
    int saw_done = 0;
    for (int i = 0; i < 400 || atomic_load_explicit(&g_race_workers_done, memory_order_acquire) < 2; i++) {
        int ld = atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire);
        int sd = atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire);
        if (ld || sd) saw_done++;
        if (i % 50 == 0) {
            atomic_store_explicit(&g_session.nav.load_done, 0, memory_order_release);
            atomic_store_explicit(&g_session.nav.source_done, 0, memory_order_release);
        }
        if (i >= 400) usleep(100);
    }
    pthread_join(t1, NULL);
    pthread_join(t2, NULL);
    assert(saw_done > 0);
}

static void test_conc_3(void) {
    char err[256] = {0};
    assert(pleb_set_active_request_origin("https://render-a.example/", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://render-a.example/");
    FakeReq main_a, main_b, req_a, req_b, req_untracked;
    init_fake_req(&main_a, 100, RT_MAIN_FRAME, "https://render-a.example/");
    init_fake_req(&main_b, 200, RT_MAIN_FRAME, "https://render-b.example/");
    init_fake_req(&req_a, 101, RT_XHR, "https://render-a.example/data.json");
    init_fake_req(&req_b, 202, RT_XHR, "https://render-b.example/data.json");
    init_fake_req(&req_untracked, 999, RT_XHR, "https://render-a.example/untracked.json");
    assert(on_before_resource_load(&g_resource_request_handler, NULL, NULL, &main_a.req, NULL) == RV_CONTINUE);
    assert(on_before_resource_load(&g_resource_request_handler, NULL, NULL, &req_a.req, NULL) == RV_CONTINUE);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 1);

    // Start render B; render A's req 101 is now stale.
    assert(pleb_set_active_request_origin("https://render-b.example/", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://render-b.example/");
    assert(on_before_resource_load(&g_resource_request_handler, NULL, NULL, &main_b.req, NULL) == RV_CONTINUE);
    assert(on_before_resource_load(&g_resource_request_handler, NULL, NULL, &req_b.req, NULL) == RV_CONTINUE);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 1);

    FakeResp resp_a, resp_b;
    init_fake_resp(&resp_a, 200, "application/json", "https://render-a.example/data.json");
    init_fake_resp(&resp_b, 200, "application/json", "https://render-b.example/data.json");

    // Stale completion for req_a must leave render B inflight == 1 and datasets empty.
    on_resource_load_complete(&g_resource_request_handler, NULL, NULL, &req_a.req, &resp_a.resp, UR_SUCCESS, 128);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 1);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.dataset_count == 0);
    pthread_mutex_unlock(&g_session.dataset_mutex);

    // Untracked completion must also be ignored.
    on_resource_load_complete(&g_resource_request_handler, NULL, NULL, &req_untracked.req, &resp_a.resp, UR_SUCCESS, 64);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 1);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.dataset_count == 0);
    pthread_mutex_unlock(&g_session.dataset_mutex);

    // Active render B completion records dataset BEFORE decrementing inflight.
    on_resource_load_complete(&g_resource_request_handler, NULL, NULL, &req_b.req, &resp_b.resp, UR_SUCCESS, 256);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 0);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.dataset_count == 1);
    assert(strcmp(g_session.nav.datasets[0].url, "https://render-b.example/data.json") == 0);
    pthread_mutex_unlock(&g_session.dataset_mutex);
    pleb_clear_datasets(&g_session);
}

static void test_schneier_2_oversized_console_rejected_before_utf8(void) {
    pleb_render_session_reset(&g_session);
    pleb_init_markers(&g_session.nav);
    atomic_store_explicit(&g_session.nav.source_done, 0, memory_order_release);
    atomic_store_explicit(&g_session.nav.html_too_large, 0, memory_order_release);

    size_t mlen = strlen(g_session.nav.marker);
    unsigned short prefix_buf[64] = {0};
    for (size_t i = 0; i < mlen; i++) prefix_buf[i] = (unsigned char)g_session.nav.marker[i];
    cef_string_t oversized = { prefix_buf, mlen + PLEB_MAX_HTML_BYTES + 1, NULL };

    atomic_store_explicit(&g_stub_utf8_conv_calls, 0, memory_order_release);
    int handled = on_console_message(&g_display_handler, NULL, 0, &oversized, NULL, 0);
    assert(handled == 1);
    assert(atomic_load_explicit(&g_stub_utf8_conv_calls, memory_order_acquire) == 0);
    assert(g_session.nav.html == NULL);
    assert(g_session.nav.pre_reveal_html == NULL);
    assert(atomic_load_explicit(&g_session.nav.html_too_large, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 1);

    // Pre-reveal oversized message is also rejected without UTF-8 conversion or allocation.
    atomic_store_explicit(&g_session.nav.source_done, 0, memory_order_release);
    atomic_store_explicit(&g_session.nav.html_too_large, 0, memory_order_release);
    size_t prlen = strlen(g_session.nav.pre_reveal_marker);
    for (size_t i = 0; i < prlen; i++) prefix_buf[i] = (unsigned char)g_session.nav.pre_reveal_marker[i];
    cef_string_t oversized_pr = { prefix_buf, prlen + PLEB_MAX_HTML_BYTES + 1, NULL };
    handled = on_console_message(&g_display_handler, NULL, 0, &oversized_pr, NULL, 0);
    assert(handled == 1);
    assert(atomic_load_explicit(&g_stub_utf8_conv_calls, memory_order_acquire) == 0);
    assert(g_session.nav.pre_reveal_html == NULL);
    assert(atomic_load_explicit(&g_session.nav.html_too_large, memory_order_acquire) == 1);

    // JS poller enforces maxHtmlBytes before emitting console IPC.
    char* js = pleb_build_poller_js_ext(NULL, g_session.nav.marker, g_session.nav.sel_err_prefix, g_session.nav.meta_marker, g_session.nav.pre_reveal_marker, g_session.nav.too_large_marker, "none", 0, 4000, 4000);
    assert(js != NULL);
    assert(strstr(js, "maxHtmlBytes=67108864") != NULL);
    assert(strstr(js, "if(exceedsMaxBytes(curHtml))") != NULL);
    assert(strstr(js, "if(exceedsMaxBytes(outHtml))") != NULL);
    assert(strstr(js, g_session.nav.too_large_marker) != NULL);
    free(js);
}

static void test_schneier_4_diag_headers_captured_and_serialized(void) {
    char err[256] = {0};
    assert(pleb_set_active_request_origin("https://waf.example/", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://waf.example/");
    FakeReq main_req;
    init_fake_req(&main_req, 777, RT_MAIN_FRAME, "https://waf.example/");
    assert(on_before_resource_load(&g_resource_request_handler, NULL, NULL, &main_req.req, NULL) == RV_CONTINUE);

    FakeResp main_resp;
    init_fake_resp(&main_resp, 202, "text/html", "https://waf.example/");
    main_resp.server = "CloudFront";
    main_resp.cf_mitigated = "challenge";
    main_resp.waf_action = "challenge";
    main_resp.retry_after = "30";
    assert(on_resource_response(&g_resource_request_handler, NULL, NULL, &main_req.req, &main_resp.resp) == 0);
    assert(atomic_load_explicit(&g_session.nav.main_response_status, memory_order_acquire) == 202);

    PlebDiagnosticHeaders snap = {0};
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    snap = g_session.nav.main_diag_headers;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);

    FILE* tmp = tmpfile();
    assert(tmp != NULL);
    pleb_write_response_full(tmp, 202, "https://waf.example/", "<p>clean</p>", 12, NULL, 0, NULL, NULL, 0, &snap);
    rewind(tmp);
    char line[1024] = {0};
    assert(fgets(line, sizeof(line), tmp) != NULL);
    assert(strstr(line, "\"diagnostic_headers\":") != NULL);
    assert(strstr(line, "\"server\":\"CloudFront\"") != NULL);
    assert(strstr(line, "\"cf_mitigated\":\"challenge\"") != NULL);
    assert(strstr(line, "\"retry_after\":\"30\"") != NULL);
    assert(strstr(line, "\"waf_action\":\"aws-waf:challenge\"") != NULL);
    fclose(tmp);
}

typedef struct {
    unsigned long gen;
    uint64_t base;
} HashStressArgs;

static void assert_all_tracked_buckets_empty(void) {
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == 0);
    for (size_t i = 0; i < PLEB_TRACKED_REQ_BUCKETS; i++) {
        assert(g_session.nav.tracked_request_buckets[i] == NULL);
    }
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 0);
}

static void* tracked_req_stress_worker(void* arg) {
    HashStressArgs* a = (HashStressArgs*)arg;
    for (uint64_t i = 0; i < 512; i++) {
        uint64_t id = a->base + i;
        assert(pleb_track_subresource_start(id, a->gen) == 1);
        assert(pleb_track_subresource_start(id, a->gen) == 1);
        if ((i & 1u) == 0u) {
            pleb_track_subresource_cancel(id, a->gen);
        } else {
            assert(pleb_complete_tracked_subresource(id, 1, 0, NULL, NULL, 0) == 1);
        }
    }
    return NULL;
}

static void test_tracked_req_hash_table_collisions_and_cap(void) {
    char err[256] = {0};
    assert(pleb_set_active_request_origin("https://hash.example/", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long gen = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);

    assert(pleb_track_subresource_start(0, gen) == 0);
    assert_all_tracked_buckets_empty();

    // Find 4 distinct nonzero request IDs that collide into the same bucket.
    uint64_t ids[4] = {0};
    size_t target_bucket = pleb_tracked_req_bucket(1);
    ids[0] = 1;
    size_t found = 1;
    for (uint64_t candidate = 2; candidate < 100000 && found < 4; candidate++) {
        if (pleb_tracked_req_bucket(candidate) == target_bucket) {
            ids[found++] = candidate;
        }
    }
    assert(found == 4);

    // Insert all 4 colliding entries (LIFO order: ids[3] -> ids[2] -> ids[1] -> ids[0]).
    for (size_t i = 0; i < 4; i++) {
        assert(pleb_track_subresource_start(ids[i], gen) == 1);
    }
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == 4);
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 4);

    // Re-tracking an existing colliding ID updates generation without duplicating count.
    assert(pleb_track_subresource_start(ids[1], gen) == 1);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == 4);
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 4);

    // Cancel middle (ids[1]), tail (ids[0]), and head (ids[3]); ids[2] must survive.
    pleb_track_subresource_cancel(ids[1], gen);
    pleb_track_subresource_cancel(ids[0], gen);
    pleb_track_subresource_cancel(ids[3], gen);
    // Canceling an already-removed ID or wrong generation must be a no-op.
    pleb_track_subresource_cancel(ids[1], gen);
    if (gen > 0) {
        pleb_track_subresource_cancel(ids[2], gen - 1);
    }
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == 1);
    assert(g_session.nav.tracked_request_buckets[target_bucket] != NULL);
    assert(g_session.nav.tracked_request_buckets[target_bucket]->request_id == ids[2]);
    assert(g_session.nav.tracked_request_buckets[target_bucket]->next == NULL);
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 1);

    // Complete surviving colliding entry and confirm bucket clears cleanly.
    assert(pleb_complete_tracked_subresource(ids[2], 1, 0, NULL, NULL, 0) == 1);
    assert_all_tracked_buckets_empty();

    // Fill to PLEB_MAX_TRACKED_REQUESTS (4096) and verify cap, overwrite, cancel, and complete.
    for (uint64_t id = 1; id <= (uint64_t)PLEB_MAX_TRACKED_REQUESTS; id++) {
        assert(pleb_track_subresource_start(id, gen) == 1);
    }
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == (size_t)PLEB_MAX_TRACKED_REQUESTS);
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == (int)PLEB_MAX_TRACKED_REQUESTS);

    assert(pleb_track_subresource_start((uint64_t)PLEB_MAX_TRACKED_REQUESTS + 1u, gen) == 0);
    assert(pleb_track_subresource_start(2048u, gen) == 1);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == (size_t)PLEB_MAX_TRACKED_REQUESTS);
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == (int)PLEB_MAX_TRACKED_REQUESTS);

    pleb_track_subresource_cancel(2048u, gen);
    assert(pleb_track_subresource_start((uint64_t)PLEB_MAX_TRACKED_REQUESTS + 1u, gen) == 1);
    assert(pleb_complete_tracked_subresource((uint64_t)PLEB_MAX_TRACKED_REQUESTS + 1u, 1, 0, NULL, NULL, 0) == 1);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.tracked_request_count == (size_t)(PLEB_MAX_TRACKED_REQUESTS - 1));
    pthread_mutex_unlock(&g_session.dataset_mutex);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == (int)(PLEB_MAX_TRACKED_REQUESTS - 1));

    // Reset clears all 256 buckets and resets counts.
    assert(pleb_set_active_request_origin("https://hash-reset.example/", err, sizeof(err)) == 1);
    assert_all_tracked_buckets_empty();

    // Concurrent multi-bucket start/re-track/cancel/complete stress (verified under TSan).
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long stress_gen = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    HashStressArgs s1 = { stress_gen, 10000u };
    HashStressArgs s2 = { stress_gen, 20000u };
    pthread_t t1, t2;
    assert(pthread_create(&t1, NULL, tracked_req_stress_worker, &s1) == 0);
    assert(pthread_create(&t2, NULL, tracked_req_stress_worker, &s2) == 0);
    pthread_join(t1, NULL);
    pthread_join(t2, NULL);
    assert_all_tracked_buckets_empty();
}

static void* session_reset_io_worker(void* arg) {
    int iters = *(int*)arg;
    char err[256] = {0};
    for (int i = 0; i < iters; i++) {
        (void)pleb_set_active_request_origin("https://reset-race.example/", err, sizeof(err));
        pthread_mutex_lock(&g_session.nav_policy_mutex);
        unsigned long gen = g_session.browser.req_generation;
        pthread_mutex_unlock(&g_session.nav_policy_mutex);
        (void)pleb_track_subresource_start((uint64_t)(i + 1), gen);
        pleb_record_blocked_redirect(gen, "race-block");
        (void)atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire);
        (void)atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire);
        (void)atomic_load_explicit(&g_session.nav.html_too_large, memory_order_acquire);
        (void)atomic_load_explicit(&g_session.nav.main_response_status, memory_order_acquire);
        (void)atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire);
        (void)pleb_complete_tracked_subresource((uint64_t)(i + 1), 1, 0, NULL, NULL, 0);
    }
    return NULL;
}

static void test_render_session_reset_clears_per_render_state_and_preserves_lifetime(void) {
    cef_browser_t fake_browser;
    memset(&fake_browser, 0, sizeof(fake_browser));

    // Populate browser-lifetime / startup-sandbox fields.
    g_session.browser.handle = &fake_browser;
    g_session.browser.closed = 0;
    g_session.browser.sandbox_report_received = 1;
    g_session.browser.render_process_terminated = 1;
    g_session.browser.render_termination_status = 7;
    g_session.browser.render_termination_error = -42;
    snprintf(g_session.browser.sandbox_probe_nonce, sizeof(g_session.browser.sandbox_probe_nonce), "nonce-keep");
    memset(&g_session.browser.sandbox_status, 0, sizeof(g_session.browser.sandbox_status));
    g_session.browser.sandbox_status.verified = 1;
    snprintf(g_session.browser.sandbox_status.platform, sizeof(g_session.browser.sandbox_status.platform), "test_sb");

    // Populate every per-render field as a dirty simulated Render 1.
    char err[256] = {0};
    assert(pleb_set_active_request_origin("https://dirty.example/", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long gen_before = g_session.browser.req_generation;
    g_session.nav.req_load_armed = 1;
    g_session.nav.allow_blank_reset = 1;
    g_session.nav.blocked_redirect = 1;
    snprintf(g_session.nav.blocked_redirect_reason, sizeof(g_session.nav.blocked_redirect_reason), "dirty-reason");
    g_session.nav.main_frame_req_id = 555;
    pleb_diag_headers_capture(&g_session.nav.main_diag_headers, "server", "dirty-server");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);

    atomic_store_explicit(&g_session.nav.load_done, 1, memory_order_release);
    atomic_store_explicit(&g_session.nav.source_done, 1, memory_order_release);
    atomic_store_explicit(&g_session.nav.html_too_large, 1, memory_order_release);
    atomic_store_explicit(&g_session.nav.main_response_status, 403, memory_order_release);
    g_session.nav.status_code = 403;
    g_session.nav.committed_main_frame = 1;
    g_session.nav.load_error = -105;
    g_session.nav.nav_count = 4;
    g_session.nav.reveal_started = 1;
    g_session.nav.html = pleb_strdup("<html>dirty</html>");
    g_session.nav.html_len = strlen(g_session.nav.html);
    g_session.nav.selector_error = pleb_strdup("bad sel");
    g_session.nav.reveal_meta = pleb_strdup("{\"revealed_panels\":[\"a\"]}");
    g_session.nav.reveal_meta_len = strlen(g_session.nav.reveal_meta);
    g_session.nav.pre_reveal_html = pleb_strdup("<html>pre</html>");
    g_session.nav.pre_reveal_html_len = strlen(g_session.nav.pre_reveal_html);
    g_session.nav.pre_reveal_url = pleb_strdup("https://dirty.example/pre");
    pleb_init_markers(&g_session.nav);
    assert(pleb_track_subresource_start(9001u, gen_before) == 1);
    assert(pleb_track_subresource_start(9002u, gen_before) == 1);
    assert(pleb_complete_tracked_subresource(
        9001u, 1, 1, pleb_strdup("https://dirty.example/data.json"), pleb_strdup("application/json"), 42) == 1);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 1);

    // Execute deterministic reset.
    pleb_render_session_reset(&g_session);

    // All browser-lifetime & sandbox fields remain intact.
    assert(g_session.browser.handle == &fake_browser);
    assert(g_session.browser.closed == 0);
    assert(g_session.browser.sandbox_report_received == 1);
    assert(g_session.browser.render_process_terminated == 1);
    assert(g_session.browser.render_termination_status == 7);
    assert(g_session.browser.render_termination_error == -42);
    assert(strcmp(g_session.browser.sandbox_probe_nonce, "nonce-keep") == 0);
    assert(g_session.browser.sandbox_status.verified == 1);
    assert(strcmp(g_session.browser.sandbox_status.platform, "test_sb") == 0);

    // All per-render atomics, flags, heap buffers, markers, nav policy, datasets, and buckets are cleared.
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.html_too_large, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.main_response_status, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 0);
    assert(g_session.nav.status_code == 0);
    assert(g_session.nav.committed_main_frame == 0);
    assert(g_session.nav.load_error == 0);
    assert(g_session.nav.nav_count == 0);
    assert(g_session.nav.reveal_started == 0);
    assert(g_session.nav.html == NULL && g_session.nav.html_len == 0);
    assert(g_session.nav.selector_error == NULL);
    assert(g_session.nav.reveal_meta == NULL && g_session.nav.reveal_meta_len == 0);
    assert(g_session.nav.pre_reveal_html == NULL && g_session.nav.pre_reveal_html_len == 0);
    assert(g_session.nav.pre_reveal_url == NULL);
    assert(g_session.nav.marker[0] == '\0');
    assert(g_session.nav.sel_err_prefix[0] == '\0');
    assert(g_session.nav.meta_marker[0] == '\0');
    assert(g_session.nav.pre_reveal_marker[0] == '\0');
    assert(g_session.nav.too_large_marker[0] == '\0');

    pthread_mutex_lock(&g_session.nav_policy_mutex);
    assert(g_session.nav.req_has_active == 0);
    assert(g_session.nav.req_load_armed == 0);
    assert(g_session.nav.req_is_local == 0);
    assert(g_session.nav.req_host[0] == '\0');
    assert(g_session.nav.blocked_redirect == 0);
    assert(g_session.nav.blocked_redirect_reason[0] == '\0');
    assert(g_session.nav.allow_blank_reset == 0);
    assert(g_session.browser.req_generation > gen_before);
    unsigned long gen_after = g_session.browser.req_generation;
    assert(g_session.nav.main_frame_req_id == 0);
    assert(g_session.nav.active_main_url_count == 0);
    assert(g_session.nav.main_diag_headers.server[0] == '\0');
    pthread_mutex_unlock(&g_session.nav_policy_mutex);

    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.dataset_count == 0);
    assert(g_session.nav.datasets[0].url == NULL && g_session.nav.datasets[0].mime_type == NULL);
    assert(g_session.nav.datasets[0].byte_count == 0 && g_session.nav.datasets[0].has_byte_count == 0);
    assert(g_session.nav.tracked_request_count == 0);
    assert(g_session.nav.active_subresource_gen == gen_after);
    for (size_t i = 0; i < PLEB_TRACKED_REQ_BUCKETS; i++) {
        assert(g_session.nav.tracked_request_buckets[i] == NULL);
    }
    pthread_mutex_unlock(&g_session.dataset_mutex);

    // Cleared markers must not falsely match arbitrary console messages.
    unsigned short msg_buf[8] = { 'h', 'e', 'l', 'l', 'o', 0 };
    cef_string_t console_msg = { msg_buf, 5, NULL };
    assert(on_console_message(&g_display_handler, NULL, 0, &console_msg, NULL, 0) == 0);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 0);

    // Stale request IDs from gen_before are rejected after reset.
    assert(pleb_track_subresource_start(9002u, gen_before) == 0);
    assert_all_tracked_buckets_empty();

    // Concurrent reset + IO-style mutations verify nav_policy_mutex -> dataset_mutex ordering
    // and C11 _Atomic consistency under TSan.
    int iters = 200;
    pthread_t io_thread;
    assert(pthread_create(&io_thread, NULL, session_reset_io_worker, &iters) == 0);
    for (int i = 0; i < iters; i++) {
        pleb_render_session_reset(&g_session);
    }
    pthread_join(io_thread, NULL);
    pleb_render_session_reset(&g_session);
    assert_all_tracked_buckets_empty();

    // Restore browser/termination fields to clean state for any subsequent calls.
    g_session.browser.handle = NULL;
    g_session.browser.sandbox_report_received = 0;
    g_session.browser.render_process_terminated = 0;
    g_session.browser.render_termination_status = 0;
    g_session.browser.render_termination_error = 0;
    g_session.browser.sandbox_probe_nonce[0] = '\0';
    memset(&g_session.browser.sandbox_status, 0, sizeof(g_session.browser.sandbox_status));

    // Verify independent PlebRenderSession instance resets without touching g_session.
    PlebRenderSession isolated = {
        .dataset_mutex = PTHREAD_MUTEX_INITIALIZER,
        .nav_policy_mutex = PTHREAD_MUTEX_INITIALIZER,
    };
    isolated.browser.handle = &fake_browser;
    isolated.browser.sandbox_status.verified = 1;
    isolated.nav.main_frame_req_id = 12001;
    isolated.nav.html = pleb_strdup("<p>iso</p>");
    isolated.nav.html_len = 10;
    isolated.nav.req_has_active = 1;
    snprintf(isolated.nav.req_host, sizeof(isolated.nav.req_host), "iso.example");
    atomic_store_explicit(&g_session.nav.load_done, 1, memory_order_release);
    pleb_render_session_reset(&isolated);
    assert(isolated.nav.html == NULL && isolated.nav.html_len == 0);
    assert(isolated.nav.req_has_active == 0 && isolated.nav.req_host[0] == '\0');
    assert(isolated.browser.req_generation == 1 && isolated.nav.active_subresource_gen == 1);
    assert(isolated.browser.handle == &fake_browser && isolated.browser.sandbox_status.verified == 1);
    assert(isolated.nav.main_frame_req_id == 0);
    // Retired IDs belong to the browser. A second release must keep both
    // generations fenced and leave the other session's output untouched.
    isolated.nav.main_frame_req_id = 12002;
    pleb_render_session_reset(&isolated);
    assert(isolated.browser.req_generation == 2 && isolated.nav.active_subresource_gen == 2);
    assert(isolated.browser.handle == &fake_browser && isolated.browser.sandbox_status.verified == 1);
    pthread_mutex_lock(&isolated.nav_policy_mutex);
    assert(pleb_is_retired_main_req_id_locked(&isolated.browser, 12001));
    assert(pleb_is_retired_main_req_id_locked(&isolated.browser, 12002));
    assert(!pleb_is_retired_main_req_id_locked(&isolated.browser, 555));
    pthread_mutex_unlock(&isolated.nav_policy_mutex);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 1);
    atomic_store_explicit(&g_session.nav.load_done, 0, memory_order_release);
    pthread_mutex_destroy(&isolated.dataset_mutex);
    pthread_mutex_destroy(&isolated.nav_policy_mutex);
}

typedef struct {
    cef_frame_t frame;
    int is_main_flag;
    const char* url;
} FakeFrame;

typedef struct {
    cef_browser_t browser;
    FakeFrame* main_frame;
    int always_loading;
    int stop_load_calls;
    int is_loading_calls;
} FakeBrowser;

typedef struct {
    cef_callback_t cb;
    _Atomic int cont_calls;
    _Atomic int cancel_calls;
    _Atomic int release_calls;
} FakeCb;

static int fake_frame_is_main(cef_frame_t* s) { return ((FakeFrame*)s)->is_main_flag; }
static cef_string_userfree_t fake_frame_get_url(cef_frame_t* s) { return make_u16(((FakeFrame*)s)->url); }
static int fake_frame_release(cef_base_ref_counted_t* s) { (void)s; return 0; }
static cef_frame_t* fake_browser_get_main_frame(cef_browser_t* s) { return &((FakeBrowser*)s)->main_frame->frame; }
static void fake_browser_stop_load(cef_browser_t* s) { ((FakeBrowser*)s)->stop_load_calls++; }
static int fake_browser_is_loading(cef_browser_t* s) {
    FakeBrowser* b = (FakeBrowser*)s;
    b->is_loading_calls++;
    return b->always_loading;
}
static void fake_cb_cont(cef_callback_t* s) {
    atomic_fetch_add_explicit(&((FakeCb*)s)->cont_calls, 1, memory_order_release);
}
static void fake_cb_cancel(cef_callback_t* s) {
    atomic_fetch_add_explicit(&((FakeCb*)s)->cancel_calls, 1, memory_order_release);
}
static void fake_cb_add_ref(cef_base_ref_counted_t* s) { (void)s; }
static int fake_cb_release(cef_base_ref_counted_t* s) {
    atomic_fetch_add_explicit(&((FakeCb*)s)->release_calls, 1, memory_order_release);
    return 0;
}

static void init_fake_frame(FakeFrame* ff, int is_main, const char* url) {
    memset(ff, 0, sizeof(*ff));
    ff->frame.base.release = fake_frame_release;
    ff->frame.is_main = fake_frame_is_main;
    ff->frame.get_url = fake_frame_get_url;
    ff->is_main_flag = is_main;
    ff->url = url;
}

static void init_fake_browser(FakeBrowser* fb, FakeFrame* main_frame, int always_loading) {
    memset(fb, 0, sizeof(*fb));
    fb->browser.get_main_frame = fake_browser_get_main_frame;
    fb->browser.stop_load = fake_browser_stop_load;
    fb->browser.is_loading = fake_browser_is_loading;
    fb->main_frame = main_frame;
    fb->always_loading = always_loading;
}

static void make_cef_str(const char* src, cef_string_t* out) {
    memset(out, 0, sizeof(*out));
    if (src) cef_string_utf8_to_utf16(src, strlen(src), out);
}

static void assert_clean_request_b_state(int expect_armed, int expect_allow_blank) {
    char err[256] = {0};
    assert(pleb_check_blocked_redirect(err, sizeof(err)) == 0);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.main_response_status, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.committed_main_frame, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 0);
    assert(g_session.nav.status_code == 0);
    assert(g_session.nav.load_error == 0);
    assert(g_session.nav.nav_count == 0);
    assert(g_session.nav.html == NULL && g_session.nav.html_len == 0);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    assert(g_session.nav.req_has_active == 1);
    assert(g_session.nav.req_load_armed == expect_armed);
    assert(g_session.nav.allow_blank_reset == expect_allow_blank);
    assert(g_session.nav.main_frame_req_id == 0);
    assert(g_session.nav.main_diag_headers.server[0] == '\0');
    assert(g_session.nav.main_diag_headers.cf_mitigated[0] == '\0');
    assert(g_session.nav.main_diag_headers.retry_after[0] == '\0');
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.dataset_count == 0);
    assert(g_session.nav.tracked_request_count == 0);
    pthread_mutex_unlock(&g_session.dataset_mutex);
}

static void fire_stale_request_n_callbacks(
    cef_resource_request_handler_t* stale_handler,
    FakeBrowser* browser,
    const char* stale_marker,
    const char* frame_url_override,
    uint64_t stale_main_id,
    uint64_t stale_xhr_id) {
    FakeReq stale_main, stale_ssrf, stale_xhr;
    FakeResp stale_resp, stale_xhr_resp;
    FakeFrame stale_frame;
    init_fake_req(&stale_main, stale_main_id, RT_MAIN_FRAME, "https://stale-a.example/");
    init_fake_req(&stale_ssrf, stale_main_id, RT_MAIN_FRAME, "http://127.0.0.1/secret");
    init_fake_req(&stale_xhr, stale_xhr_id, RT_XHR, "https://stale-a.example/stale.json");
    init_fake_resp(&stale_resp, 403, "text/html", "https://stale-a.example/");
    stale_resp.server = "cloudflare";
    stale_resp.cf_mitigated = "challenge";
    stale_resp.retry_after = "60";
    init_fake_resp(&stale_xhr_resp, 200, "application/json", "https://stale-a.example/stale.json");
    init_fake_frame(&stale_frame, 1, frame_url_override ? frame_url_override : "https://stale-a.example/");

    // Exercise both the saved per-request handler from Request N and the static fallback handler.
    cef_resource_request_handler_t* handlers[2] = { stale_handler, &g_resource_request_handler };
    for (int i = 0; i < 2; i++) {
        cef_resource_request_handler_t* h = handlers[i];
        if (!h) continue;
        assert(on_before_resource_load(h, &browser->browser, &stale_frame.frame, &stale_main.req, NULL) == RV_CANCEL);
        assert(on_before_resource_load(h, &browser->browser, &stale_frame.frame, &stale_ssrf.req, NULL) == RV_CANCEL);
        assert(on_before_resource_load(h, &browser->browser, &stale_frame.frame, &stale_xhr.req, NULL) == RV_CANCEL);

        cef_string_t redir_pub, redir_ssrf;
        make_cef_str("https://stale-redir.example/", &redir_pub);
        make_cef_str("http://169.254.169.254/latest/meta-data/", &redir_ssrf);
        on_resource_redirect(h, &browser->browser, &stale_frame.frame, &stale_main.req, &stale_resp.resp, &redir_pub);
        on_resource_redirect(h, &browser->browser, &stale_frame.frame, &stale_main.req, &stale_resp.resp, &redir_ssrf);
        assert(redir_pub.length == 0);
        assert(redir_ssrf.length == 0);
        cef_string_clear(&redir_pub);
        cef_string_clear(&redir_ssrf);

        assert(on_resource_response(h, &browser->browser, &stale_frame.frame, &stale_main.req, &stale_resp.resp) == 0);
        on_resource_load_complete(h, &browser->browser, &stale_frame.frame, &stale_xhr.req, &stale_xhr_resp.resp, UR_SUCCESS, 512);
    }

    // Stale UI/navigation callbacks.
    assert(on_before_browse(&g_request_handler, &browser->browser, &stale_frame.frame, &stale_main.req, 0, 0) == 1);
    assert(on_before_browse(&g_request_handler, &browser->browser, &stale_frame.frame, &stale_ssrf.req, 0, 1) == 1);
    on_loading_state_change(&g_load_handler, &browser->browser, 0, 0, 0);
    on_load_start(&g_load_handler, &browser->browser, &stale_frame.frame, 0);
    on_load_end(&g_load_handler, &browser->browser, &stale_frame.frame, 403);
    cef_string_t failed_url;
    make_cef_str("https://stale-a.example/", &failed_url);
    on_load_error(&g_load_handler, &browser->browser, &stale_frame.frame, -118, NULL, &failed_url);
    cef_string_clear(&failed_url);

    // Stale console IPC carrying Request N's previous marker must be ignored.
    if (stale_marker && stale_marker[0]) {
        char payload[128];
        snprintf(payload, sizeof(payload), "%s<main>stale-a</main>", stale_marker);
        cef_string_t msg;
        make_cef_str(payload, &msg);
        assert(on_console_message(&g_display_handler, &browser->browser, 0, &msg, NULL, 0) == 0);
        cef_string_clear(&msg);
    }
}

static void test_lifecycle_timeout_stop_reset_stale_callbacks_pre_and_post_latch(void) {
    pleb_render_session_reset(&g_session);
    FakeFrame frame_a;
    init_fake_frame(&frame_a, 1, "https://stale-a.example/");
    FakeBrowser browser;
    init_fake_browser(&browser, &frame_a, 1); // stays loading across all 50 stop iterations
    g_session.browser.handle = &browser.browser;

    // 1. Start Request N, latch main_frame_req_id=5001, track XHR 6001, receive 403 challenge response.
    char err[256] = {0};
    pleb_init_markers(&g_session.nav);
    char stale_marker[32];
    snprintf(stale_marker, sizeof(stale_marker), "%s", g_session.nav.marker);
    assert(pleb_set_active_request_origin("https://stale-a.example/", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://stale-a.example/");
    FakeReq req_n_main, req_n_xhr;
    init_fake_req(&req_n_main, 5001, RT_MAIN_FRAME, "https://stale-a.example/");
    init_fake_req(&req_n_xhr, 6001, RT_XHR, "https://stale-a.example/stale.json");
    cef_resource_request_handler_t* handler_n =
        get_resource_request_handler(&g_request_handler, &browser.browser, &frame_a.frame, &req_n_main.req, 1, 0, NULL, NULL);
    assert(handler_n != NULL && handler_n != &g_resource_request_handler);
    assert(on_before_resource_load(handler_n, &browser.browser, &frame_a.frame, &req_n_main.req, NULL) == RV_CONTINUE);
    assert(on_before_resource_load(handler_n, &browser.browser, &frame_a.frame, &req_n_xhr.req, NULL) == RV_CONTINUE);
    FakeResp resp_n;
    init_fake_resp(&resp_n, 403, "text/html", "https://stale-a.example/");
    resp_n.server = "cloudflare";
    resp_n.cf_mitigated = "challenge";
    assert(on_resource_response(handler_n, &browser.browser, &frame_a.frame, &req_n_main.req, &resp_n.resp) == 0);
    assert(atomic_load_explicit(&g_session.nav.main_response_status, memory_order_acquire) == 403);

    // 2. Request N times out -> pleb_stop_previous_load() pumps bounded 50 iterations and exits early.
    pleb_stop_previous_load();
    assert(browser.stop_load_calls == 1);
    assert(browser.is_loading_calls == 51); // 1 initial check + 50 loop checks

    // 3. Reset session and initialize Request N+1 origin (before arming).
    pleb_render_session_reset(&g_session);
    pleb_init_markers(&g_session.nav);
    assert(strcmp(stale_marker, g_session.nav.marker) != 0);
    assert(pleb_set_active_request_origin("https://fresh-b.example/", err, sizeof(err)) == 1);

    // Phase B: after origin set, before pleb_arm_active_navigation (main_frame_req_id == 0).
    on_loading_state_change(&g_load_handler, &browser.browser, 1, 0, 0);
    fire_stale_request_n_callbacks(handler_n, &browser, stale_marker, "https://stale-a.example/", 5001, 6001);
    // Querying a fresh handler while unarmed must return a generation-0 canceling handler.
    cef_resource_request_handler_t* unarmed_h =
        get_resource_request_handler(&g_request_handler, &browser.browser, &frame_a.frame, &req_n_main.req, 1, 0, NULL, NULL);
    assert(unarmed_h != NULL && unarmed_h != &g_resource_request_handler);
    assert(on_before_resource_load(unarmed_h, &browser.browser, &frame_a.frame, &req_n_main.req, NULL) == RV_CANCEL);
    unarmed_h->base.release(&unarmed_h->base);
    assert_clean_request_b_state(0, 0);

    // Phase C: during allow_blank_reset, stale non-about:blank callbacks cancel silently,
    // while about:blank navigation and completion are accepted.
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    g_session.nav.allow_blank_reset = 1;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    fire_stale_request_n_callbacks(handler_n, &browser, stale_marker, "https://stale-a.example/", 5001, 6001);
    assert_clean_request_b_state(0, 1);

    FakeReq blank_req;
    FakeFrame blank_frame;
    init_fake_req(&blank_req, 5050, RT_MAIN_FRAME, "about:blank");
    init_fake_frame(&blank_frame, 1, "about:blank");
    assert(on_before_browse(&g_request_handler, &browser.browser, &blank_frame.frame, &blank_req.req, 0, 0) == 0);
    assert(get_resource_request_handler(&g_request_handler, &browser.browser, &blank_frame.frame, &blank_req.req, 1, 0, NULL, NULL) == NULL);
    browser.main_frame = &blank_frame;
    on_loading_state_change(&g_load_handler, &browser.browser, 0, 0, 0);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 1);
    browser.main_frame = &frame_a;

    // Phase D: armed for Request N+1, BEFORE main_frame_req_id is latched (main_frame_req_id == 0).
    pleb_arm_active_navigation("https://fresh-b.example/");
    // Test saved handler, static handler, retired req_id 5001 via fresh handler, AND unseen req_id 5099.
    fire_stale_request_n_callbacks(handler_n, &browser, stale_marker, "https://stale-a.example/", 5001, 6001);
    cef_resource_request_handler_t* fresh_retired_h =
        get_resource_request_handler(&g_request_handler, &browser.browser, &frame_a.frame, &req_n_main.req, 1, 0, NULL, NULL);
    assert(fresh_retired_h != NULL && fresh_retired_h != &g_resource_request_handler);
    assert(on_before_resource_load(fresh_retired_h, &browser.browser, &frame_a.frame, &req_n_main.req, NULL) == RV_CANCEL);
    fresh_retired_h->base.release(&fresh_retired_h->base);
    fire_stale_request_n_callbacks(NULL, &browser, stale_marker, "https://stale-a.example/", 5099, 6002);

    // Pre-latch on_resource_response with req_id==0 or fresh URL must NOT latch or leak headers.
    FakeReq req_zero;
    FakeResp resp_zero;
    init_fake_req(&req_zero, 0, RT_MAIN_FRAME, "https://fresh-b.example/");
    init_fake_resp(&resp_zero, 403, "text/html", "https://fresh-b.example/");
    resp_zero.cf_mitigated = "challenge";
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame_a.frame, &req_zero.req, &resp_zero.resp) == 0);
    // Pre-latch on_load_end even for matching URL and NULL failedUrl error must be rejected.
    FakeFrame frame_b;
    init_fake_frame(&frame_b, 1, "https://fresh-b.example/");
    on_load_end(&g_load_handler, &browser.browser, &frame_b.frame, 403);
    on_load_error(&g_load_handler, &browser.browser, &frame_b.frame, -118, NULL, NULL);
    assert_clean_request_b_state(1, 0);

    // Phase E: Request N+1 latches main_frame_req_id=7001, redirects to public IP https://1.1.1.1/final
    // (async destination lookup resolves offline with zero DNS traffic), receives 200 + server: origin-b,
    // commits, dumps DOM, and records XHR dataset.
    FakeReq req_b_main, req_b_redir, req_b_xhr;
    init_fake_req(&req_b_main, 7001, RT_MAIN_FRAME, "https://fresh-b.example/");
    init_fake_req(&req_b_redir, 7001, RT_MAIN_FRAME, "https://1.1.1.1/final");
    init_fake_req(&req_b_xhr, 7002, RT_XHR, "https://1.1.1.1/api.json");
    cef_resource_request_handler_t* handler_b =
        get_resource_request_handler(&g_request_handler, &browser.browser, &frame_b.frame, &req_b_main.req, 1, 0, NULL, NULL);
    assert(handler_b != NULL && handler_b != &g_resource_request_handler);
    assert(on_before_browse(&g_request_handler, &browser.browser, &frame_b.frame, &req_b_main.req, 0, 0) == 0);
    assert(on_before_resource_load(handler_b, &browser.browser, &frame_b.frame, &req_b_main.req, NULL) == RV_CONTINUE);

    // Same-generation cross-host public redirect preserves normal navigation and async DNS continuation.
    FakeResp resp_b_redir, resp_b_final, resp_b_xhr;
    init_fake_resp(&resp_b_redir, 302, "text/html", "https://fresh-b.example/");
    cef_string_t redir_b;
    make_cef_str("https://1.1.1.1/final", &redir_b);
    on_resource_redirect(handler_b, &browser.browser, &frame_b.frame, &req_b_main.req, &resp_b_redir.resp, &redir_b);
    assert(redir_b.length > 0);
    cef_string_clear(&redir_b);

    FakeCb cb_b;
    memset(&cb_b, 0, sizeof(cb_b));
    cb_b.cb.base.add_ref = fake_cb_add_ref;
    cb_b.cb.base.release = fake_cb_release;
    cb_b.cb.cont = fake_cb_cont;
    cb_b.cb.cancel = fake_cb_cancel;
    assert(on_before_resource_load(handler_b, &browser.browser, &frame_b.frame, &req_b_redir.req, &cb_b.cb) == RV_CONTINUE_ASYNC);
    for (int i = 0; i < 500 && atomic_load_explicit(&cb_b.release_calls, memory_order_acquire) == 0; i++) {
        usleep(1000);
    }
    assert(atomic_load_explicit(&cb_b.release_calls, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&cb_b.cont_calls, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&cb_b.cancel_calls, memory_order_acquire) == 0);

    init_fake_resp(&resp_b_final, 200, "text/html", "https://1.1.1.1/final");
    resp_b_final.server = "origin-b";
    assert(on_resource_response(handler_b, &browser.browser, &frame_b.frame, &req_b_redir.req, &resp_b_final.resp) == 0);
    assert(on_before_resource_load(handler_b, &browser.browser, &frame_b.frame, &req_b_xhr.req, &cb_b.cb) == RV_CONTINUE);

    // Fire stale Request N callbacks again AFTER Request N+1 latched and received its 200 response.
    fire_stale_request_n_callbacks(handler_n, &browser, stale_marker, "https://stale-a.example/", 5001, 6001);

    FakeFrame frame_b_final;
    init_fake_frame(&frame_b_final, 1, "https://1.1.1.1/final");
    on_loading_state_change(&g_load_handler, &browser.browser, 1, 0, 0);
    on_load_start(&g_load_handler, &browser.browser, &frame_b_final.frame, 0);
    on_load_end(&g_load_handler, &browser.browser, &frame_b_final.frame, 200);
    init_fake_resp(&resp_b_xhr, 200, "application/json", "https://1.1.1.1/api.json");
    on_resource_load_complete(handler_b, &browser.browser, &frame_b_final.frame, &req_b_xhr.req, &resp_b_xhr.resp, UR_SUCCESS, 256);
    on_loading_state_change(&g_load_handler, &browser.browser, 0, 0, 0);

    // Fresh Request N+1 console DOM dump succeeds.
    char fresh_payload[128];
    snprintf(fresh_payload, sizeof(fresh_payload), "%s<main>fresh-b</main>", g_session.nav.marker);
    cef_string_t fresh_msg;
    make_cef_str(fresh_payload, &fresh_msg);
    assert(on_console_message(&g_display_handler, &browser.browser, 0, &fresh_msg, NULL, 0) == 1);
    cef_string_clear(&fresh_msg);

    assert(pleb_check_blocked_redirect(err, sizeof(err)) == 0);
    assert(g_session.nav.status_code == 200);
    assert(g_session.nav.load_error == 0);
    assert(atomic_load_explicit(&g_session.nav.committed_main_frame, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&g_session.nav.source_done, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&g_session.nav.main_response_status, memory_order_acquire) == 200);
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 0);
    assert(g_session.nav.html != NULL && g_session.nav.html_len == strlen("<main>fresh-b</main>") &&
           memcmp(g_session.nav.html, "<main>fresh-b</main>", g_session.nav.html_len) == 0);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    assert(g_session.nav.main_frame_req_id == 7001);
    assert(strcmp(g_session.nav.main_diag_headers.server, "origin-b") == 0);
    assert(g_session.nav.main_diag_headers.cf_mitigated[0] == '\0');
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    pthread_mutex_lock(&g_session.dataset_mutex);
    assert(g_session.nav.dataset_count == 1);
    assert(strcmp(g_session.nav.datasets[0].url, "https://1.1.1.1/api.json") == 0);
    pthread_mutex_unlock(&g_session.dataset_mutex);

    handler_n->base.release(&handler_n->base);
    handler_b->base.release(&handler_b->base);
    g_session.browser.handle = NULL;
    pleb_render_session_reset(&g_session);
}

typedef struct {
    cef_resource_request_handler_t* stale_handler;
    _Atomic int stop;
    _Atomic int iters;
} StaleIoArgs;

static void* stale_io_race_worker(void* arg) {
    StaleIoArgs* a = (StaleIoArgs*)arg;
    FakeReq stale_main, stale_xhr;
    FakeResp stale_resp, stale_xhr_resp;
    FakeFrame stale_frame;
    init_fake_req(&stale_main, 8101, RT_MAIN_FRAME, "https://retry.example/page");
    init_fake_req(&stale_xhr, 8102, RT_XHR, "https://retry.example/stale.json");
    init_fake_resp(&stale_resp, 403, "text/html", "https://retry.example/page");
    stale_resp.cf_mitigated = "challenge";
    init_fake_resp(&stale_xhr_resp, 200, "application/json", "https://retry.example/stale.json");
    init_fake_frame(&stale_frame, 1, "https://retry.example/page");

    while (!atomic_load_explicit(&a->stop, memory_order_acquire)) {
        assert(on_before_resource_load(a->stale_handler, NULL, &stale_frame.frame, &stale_main.req, NULL) == RV_CANCEL);
        assert(on_resource_response(a->stale_handler, NULL, &stale_frame.frame, &stale_main.req, &stale_resp.resp) == 0);
        assert(on_resource_response(&g_resource_request_handler, NULL, &stale_frame.frame, &stale_main.req, &stale_resp.resp) == 0);
        on_resource_load_complete(a->stale_handler, NULL, &stale_frame.frame, &stale_xhr.req, &stale_xhr_resp.resp, UR_SUCCESS, 99);
        cef_string_t redir;
        make_cef_str("http://127.0.0.1/boom", &redir);
        on_resource_redirect(a->stale_handler, NULL, &stale_frame.frame, &stale_main.req, &stale_resp.resp, &redir);
        assert(redir.length == 0);
        cef_string_clear(&redir);
        atomic_fetch_add_explicit(&a->iters, 1, memory_order_relaxed);
    }
    return NULL;
}

static void test_lifecycle_same_url_retry_and_async_dns_fence(void) {
    pleb_render_session_reset(&g_session);
    char err[256] = {0};
    FakeFrame frame;
    init_fake_frame(&frame, 1, "https://retry.example/page");
    FakeBrowser browser;
    init_fake_browser(&browser, &frame, 0);
    g_session.browser.handle = &browser.browser;

    // Request N on https://retry.example/page gets req_id=8101.
    assert(pleb_set_active_request_origin("https://retry.example/page", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://retry.example/page");
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long gen_n = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    FakeReq req_n, req_n1;
    init_fake_req(&req_n, 8101, RT_MAIN_FRAME, "https://retry.example/page");
    init_fake_req(&req_n1, 8102, RT_MAIN_FRAME, "https://retry.example/page");
    cef_resource_request_handler_t* handler_n =
        get_resource_request_handler(&g_request_handler, &browser.browser, &frame.frame, &req_n.req, 1, 0, NULL, NULL);
    assert(on_before_resource_load(handler_n, &browser.browser, &frame.frame, &req_n.req, NULL) == RV_CONTINUE);

    // Reset -> retry exact same URL as Request N+1.
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin("https://retry.example/page", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://retry.example/page");
    assert(pleb_generation_is_current(gen_n) == 0);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    unsigned long gen_n1 = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    assert(pleb_generation_is_current(gen_n1) == 1);

    // Queue a stale DNS lookup for gen_n pointing at numeric public IP 1.1.1.1 (no network DNS),
    // ensuring pleb_lookup_main cancels instead of calling cont() for stale generations.
    FakeCb cb;
    memset(&cb, 0, sizeof(cb));
    cb.cb.base.add_ref = fake_cb_add_ref;
    cb.cb.base.release = fake_cb_release;
    cb.cb.cont = fake_cb_cont;
    cb.cb.cancel = fake_cb_cancel;
    pthread_mutex_lock(&g_lookup_mutex);
    if (g_lookup_workers < 1) {
        pthread_t worker;
        assert(pthread_create(&worker, NULL, pleb_lookup_main, NULL) == 0);
        pthread_detach(worker);
        g_lookup_workers++;
    }
    PlebLookup* lookup = (PlebLookup*)calloc(1, sizeof(*lookup));
    PlebLookupWaiter* waiter = (PlebLookupWaiter*)calloc(1, sizeof(*waiter));
    assert(lookup != NULL && waiter != NULL);
    snprintf(lookup->host, sizeof(lookup->host), "1.1.1.1");
    snprintf(lookup->named_host, sizeof(lookup->named_host), "retry.example");
    lookup->generation = gen_n;
    waiter->callback = &cb.cb;
    waiter->is_main_frame = 1;
    lookup->waiters = waiter;
    lookup->next = g_lookups;
    g_lookups = lookup;
    g_lookup_waiting++;
    pthread_cond_signal(&g_lookup_ready);
    pthread_mutex_unlock(&g_lookup_mutex);
    for (int i = 0; i < 500 && atomic_load_explicit(&cb.release_calls, memory_order_acquire) == 0; i++) {
        usleep(1000);
    }
    assert(atomic_load_explicit(&cb.release_calls, memory_order_acquire) == 1);
    assert(atomic_load_explicit(&cb.cont_calls, memory_order_acquire) == 0);
    assert(atomic_load_explicit(&cb.cancel_calls, memory_order_acquire) == 1);

    // Hammer stale IO callbacks from another thread while Request N+1 completes on the same URL.
    StaleIoArgs race = { .stale_handler = handler_n };
    pthread_t io_thread;
    assert(pthread_create(&io_thread, NULL, stale_io_race_worker, &race) == 0);
    for (int i = 0; i < 200 && atomic_load_explicit(&race.iters, memory_order_relaxed) < 20; i++) {
        usleep(100);
    }

    // Same-URL Request N+1 latches 8102; stale on_load_end(403) before response is rejected.
    on_load_end(&g_load_handler, &browser.browser, &frame.frame, 403);
    assert(atomic_load_explicit(&g_session.nav.committed_main_frame, memory_order_acquire) == 0);
    cef_resource_request_handler_t* handler_n1 =
        get_resource_request_handler(&g_request_handler, &browser.browser, &frame.frame, &req_n1.req, 1, 0, NULL, NULL);
    assert(on_before_resource_load(handler_n1, &browser.browser, &frame.frame, &req_n1.req, NULL) == RV_CONTINUE);
    on_load_end(&g_load_handler, &browser.browser, &frame.frame, 403);
    assert(atomic_load_explicit(&g_session.nav.committed_main_frame, memory_order_acquire) == 0);

    FakeResp resp_n1;
    init_fake_resp(&resp_n1, 200, "text/html", "https://retry.example/page");
    resp_n1.server = "origin-retry";
    assert(on_resource_response(handler_n1, &browser.browser, &frame.frame, &req_n1.req, &resp_n1.resp) == 0);
    // Even if a stale on_load_end(403) arrives after N+1's 200 response, fenced 200 wins.
    on_load_end(&g_load_handler, &browser.browser, &frame.frame, 403);
    assert(g_session.nav.status_code == 200);
    assert(atomic_load_explicit(&g_session.nav.committed_main_frame, memory_order_acquire) == 1);

    atomic_store_explicit(&race.stop, 1, memory_order_release);
    pthread_join(io_thread, NULL);
    assert(atomic_load_explicit(&race.iters, memory_order_relaxed) > 0);
    assert(pleb_check_blocked_redirect(err, sizeof(err)) == 0);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    assert(g_session.nav.main_frame_req_id == 8102);
    assert(strcmp(g_session.nav.main_diag_headers.server, "origin-retry") == 0);
    assert(g_session.nav.main_diag_headers.cf_mitigated[0] == '\0');
    pthread_mutex_unlock(&g_session.nav_policy_mutex);

    handler_n->base.release(&handler_n->base);
    handler_n1->base.release(&handler_n1->base);
    g_session.browser.handle = NULL;
    pleb_render_session_reset(&g_session);
}

static void test_navigation_uses_cef_spec_without_relaxing_identity(void) {
    const char* requested = "https://Example.COM:443/odd|path?q=|#first";
    const char* canonical = "https://example.com/odd%7Cpath?q=|#first";
    char err[256] = {0};
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin(requested, err, sizeof(err)));
    cef_string_t target = {};

    // An invalid CEF spec or an origin change cannot arm the load.
    const char* rejected[] = {
        NULL, "https://other.example/odd%7Cpath?q=|", "https://example.com:444/odd%7Cpath?q=|",
        "http://example.com/odd%7Cpath?q=|", "https://user@example.com/odd%7Cpath?q=|"
    };
    for (size_t i = 0; i < sizeof(rejected) / sizeof(*rejected); ++i) {
        stub_created_url = rejected[i];
        assert(!pleb_prepare_main_frame_load(requested, &target));
        assert(!g_session.nav.req_load_armed);
        cef_string_clear(&target);
    }

    stub_created_url = canonical;
    assert(pleb_prepare_main_frame_load(requested, &target));
    char* loaded = pleb_cef_string_ref_to_cstr(&target);
    assert(loaded && strcmp(loaded, canonical) == 0);
    free(loaded);
    cef_string_clear(&target);
    stub_created_url = NULL;

    FakeFrame frame;
    init_fake_frame(&frame, 1, canonical);
    FakeReq req;
    const char* stale[] = {
        requested, "https://example.com/odd%257Cpath?q=|", "https://example.com/odd%7Cpath?q=%7C",
        "https://example.com/odd%7Cpath/extra?q=|", "https://example.com/odd%7Cpath?q=x"
    };
    for (size_t i = 0; i < sizeof(stale) / sizeof(*stale); ++i) {
        init_fake_req(&req, 9400 + i, RT_MAIN_FRAME, stale[i]);
        assert(on_before_browse(&g_request_handler, NULL, &frame.frame, &req.req, 0, 0) == 1);
        assert(on_before_resource_load(&g_resource_request_handler, NULL, &frame.frame, &req.req, NULL) == RV_CANCEL);
        assert(g_session.nav.main_frame_req_id == 0);
    }
    init_fake_req(&req, 9450, RT_MAIN_FRAME, "https://example.com/odd%7Cpath?q=|");
    assert(on_before_browse(&g_request_handler, NULL, &frame.frame, &req.req, 0, 0) == 0);
    assert(on_before_resource_load(&g_resource_request_handler, NULL, &frame.frame, &req.req, NULL) == RV_CONTINUE);
    assert(g_session.nav.main_frame_req_id == 9450);
    pleb_render_session_reset(&g_session);
}

static void test_lifecycle_startup_about_blank_and_nav_url_matching(void) {
    // 1. Verify startup about:blank (req_generation == 0) still commits for sandbox probe.
    unsigned long saved_gen = g_session.browser.req_generation;
    int saved_active = g_session.nav.req_has_active;
    g_session.browser.req_generation = 0;
    g_session.nav.req_has_active = 0;
    atomic_store_explicit(&g_session.nav.committed_main_frame, 0, memory_order_release);
    FakeFrame blank_frame;
    init_fake_frame(&blank_frame, 1, "about:blank");
    FakeReq blank_req;
    init_fake_req(&blank_req, 1, RT_MAIN_FRAME, "about:blank");
    assert(on_before_browse(&g_request_handler, NULL, &blank_frame.frame, &blank_req.req, 0, 0) == 0);
    assert(get_resource_request_handler(&g_request_handler, NULL, &blank_frame.frame, &blank_req.req, 1, 0, NULL, NULL) == NULL);
    on_load_end(&g_load_handler, NULL, &blank_frame.frame, 0);
    assert(atomic_load_explicit(&g_session.nav.committed_main_frame, memory_order_acquire) == 1);
    g_session.browser.req_generation = saved_gen;
    g_session.nav.req_has_active = saved_active;

    // 2. Verify URL normalization rules for active navigation matching.
    assert(pleb_urls_match_nav("https://example.com", "https://example.com/") == 1);
    assert(pleb_urls_match_nav("https://Example.COM:443/a?b=1#x", "https://example.com/a?b=1#y") == 1);
    assert(pleb_urls_match_nav("http://example.com/a?b=1", "https://example.com/a?b=1") == 1);
    assert(pleb_urls_match_nav("http://example.com:80/a", "https://example.com:443/a") == 1);
    assert(pleb_urls_match_nav("http://[::1]:8080/a", "http://[::1]:8080/a") == 1);
    assert(pleb_urls_match_nav("https://example.com/a", "http://example.com/a") == 0);
    assert(pleb_urls_match_nav("https://example.com/a", "https://example.com/b") == 0);
    assert(pleb_urls_match_nav("https://example.com/a?x=1", "https://example.com/a?x=2") == 0);
    assert(pleb_urls_match_nav("https://example.com/a", "https://other.example/a") == 0);
    assert(pleb_urls_match_nav("http://[::1]:8080/a", "http://[::1]:9090/a") == 0);
    assert(pleb_urls_match_nav("https://user@example.com/a", "https://user@example.com/a") == 0);
    assert(pleb_urls_match_nav("https://example.com/a", "about:blank") == 0);

    // 3. Verify active Request N+1 SSRF redirect blocking and HTTP 204 completion still work.
    pleb_render_session_reset(&g_session);
    char err[256] = {0};
    assert(pleb_set_active_request_origin("https://pub.example/", err, sizeof(err)) == 1);
    pleb_arm_active_navigation("https://pub.example/");
    FakeReq pub_req;
    FakeResp pub_resp;
    FakeFrame pub_frame;
    FakeBrowser browser;
    init_fake_req(&pub_req, 9201, RT_MAIN_FRAME, "https://pub.example/");
    init_fake_resp(&pub_resp, 204, "text/plain", "https://pub.example/");
    init_fake_frame(&pub_frame, 1, "https://pub.example/");
    init_fake_browser(&browser, &pub_frame, 0);
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &pub_frame.frame, &pub_req.req, NULL) == RV_CONTINUE);
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &pub_frame.frame, &pub_req.req, &pub_resp.resp) == 0);
    on_loading_state_change(&g_load_handler, &browser.browser, 0, 0, 0);
    assert(atomic_load_explicit(&g_session.nav.load_done, memory_order_acquire) == 1);

    cef_string_t ssrf_redir;
    make_cef_str("http://169.254.169.254/latest/meta-data/", &ssrf_redir);
    on_resource_redirect(&g_resource_request_handler, &browser.browser, &pub_frame.frame, &pub_req.req, &pub_resp.resp, &ssrf_redir);
    assert(ssrf_redir.length == 0);
    cef_string_clear(&ssrf_redir);
    assert(pleb_check_blocked_redirect(err, sizeof(err)) == 1);
    pleb_render_session_reset(&g_session);
}

static void test_cache_custody_multi_hop_and_multi_header(void) {
    char err[256] = {0};
    FakeFrame frame;
    init_fake_frame(&frame, 1, "https://example.org/start");
    FakeBrowser browser;
    init_fake_browser(&browser, &frame, 0);
    g_session.browser.handle = &browser.browser;

    // Helper arms navigation via real pleb_advance_navigation_locked.
    // 1. Clean 302 -> 200 chain captures redirect URL and complete=1, no_store=0, set_cookie=0.
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin("https://example.org/start", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    pleb_advance_navigation_locked(&g_session, PLEB_NAV_ARM_LOAD, "https://example.org/start");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    FakeReq req1;
    init_fake_req(&req1, 10, RT_MAIN_FRAME, "https://example.org/start");
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, NULL) == RV_CONTINUE);
    FakeResp redir_resp;
    init_fake_resp(&redir_resp, 302, "text/plain", "https://example.org/start");
    redir_resp.hdr_keys[0] = "Cache-Control";
    redir_resp.hdr_vals[0] = "public, max-age=60";
    redir_resp.hdr_count = 1;
    cef_string_t next_url;
    make_cef_str("https://example.org/final", &next_url);
    on_resource_redirect(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &redir_resp.resp, &next_url);
    cef_string_clear(&next_url);
    FakeResp final_resp;
    init_fake_resp(&final_resp, 200, "text/html", "https://example.org/final");
    final_resp.hdr_keys[0] = "Content-Type";
    final_resp.hdr_vals[0] = "text/html";
    final_resp.hdr_keys[1] = "Cache-Control";
    final_resp.hdr_vals[1] = "private, max-age=30";
    final_resp.hdr_count = 2;
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &final_resp.resp) == 0);
    assert(g_session.nav.cache_custody.complete == 1);
    assert(g_session.nav.cache_custody.seen_final == 1);
    assert(g_session.nav.cache_custody.has_no_store == 0);
    assert(g_session.nav.cache_custody.has_set_cookie == 0);
    assert(g_session.nav.cache_custody.redirect_url_count == 1);
    assert(strcmp(g_session.nav.cache_custody.redirect_urls[0], "https://example.org/final") == 0);

    // 2. Redirect hop with second Cache-Control: no-store + clean final 200 preserves has_no_store=1.
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin("https://example.org/start", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    pleb_advance_navigation_locked(&g_session, PLEB_NAV_ARM_LOAD, "https://example.org/start");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    init_fake_req(&req1, 11, RT_MAIN_FRAME, "https://example.org/start");
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, NULL) == RV_CONTINUE);
    init_fake_resp(&redir_resp, 302, "text/plain", "https://example.org/start");
    redir_resp.hdr_keys[0] = "Cache-Control";
    redir_resp.hdr_vals[0] = "public";
    redir_resp.hdr_keys[1] = "Cache-Control";
    redir_resp.hdr_vals[1] = "NO-STORE";
    redir_resp.hdr_keys[2] = "Set-Cookie";
    redir_resp.hdr_vals[2] = "sid=1";
    redir_resp.hdr_count = 3;
    make_cef_str("https://example.org/final", &next_url);
    on_resource_redirect(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &redir_resp.resp, &next_url);
    cef_string_clear(&next_url);
    init_fake_resp(&final_resp, 200, "text/html", "https://example.org/final");
    final_resp.hdr_keys[0] = "Content-Type";
    final_resp.hdr_vals[0] = "text/html";
    final_resp.hdr_count = 1;
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &final_resp.resp) == 0);
    assert(g_session.nav.cache_custody.has_no_store == 1);
    assert(g_session.nav.cache_custody.has_set_cookie == 1);

    // 3. Malformed Cache-Control marks complete=0.
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin("https://example.org/bad", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    pleb_advance_navigation_locked(&g_session, PLEB_NAV_ARM_LOAD, "https://example.org/bad");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    init_fake_req(&req1, 12, RT_MAIN_FRAME, "https://example.org/bad");
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, NULL) == RV_CONTINUE);
    init_fake_resp(&final_resp, 200, "text/html", "https://example.org/bad");
    final_resp.hdr_keys[0] = "Cache-Control";
    final_resp.hdr_vals[0] = "ext=\"unterminated";
    final_resp.hdr_count = 1;
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &final_resp.resp) == 0);
    assert(g_session.nav.cache_custody.complete == 0);

    // 4. Empty header map marks complete=0.
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin("https://example.org/empty", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    pleb_advance_navigation_locked(&g_session, PLEB_NAV_ARM_LOAD, "https://example.org/empty");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    init_fake_req(&req1, 13, RT_MAIN_FRAME, "https://example.org/empty");
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, NULL) == RV_CONTINUE);
    init_fake_resp(&final_resp, 200, "text/html", "https://example.org/empty");
    final_resp.hdr_count = 0;
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &final_resp.resp) == 0);
    assert(g_session.nav.cache_custody.complete == 0);

    // 5. Client-side new main_frame_req_id preserves prior hop's has_no_store and pushes URL.
    pleb_render_session_reset(&g_session);
    assert(pleb_set_active_request_origin("https://example.org/hop1", err, sizeof(err)) == 1);
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    pleb_advance_navigation_locked(&g_session, PLEB_NAV_ARM_LOAD, "https://example.org/hop1");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    init_fake_req(&req1, 14, RT_MAIN_FRAME, "https://example.org/hop1");
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, NULL) == RV_CONTINUE);
    init_fake_resp(&final_resp, 200, "text/html", "https://example.org/hop1");
    final_resp.hdr_keys[0] = "Cache-Control";
    final_resp.hdr_vals[0] = "no-store";
    final_resp.hdr_count = 1;
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame.frame, &req1.req, &final_resp.resp) == 0);
    // Commit hop1 before client-side navigation starts hop2 (matching real CEF lifecycle).
    FakeFrame frame_hop1;
    init_fake_frame(&frame_hop1, 1, "https://example.org/hop1");
    on_load_start(&g_load_handler, &browser.browser, &frame_hop1.frame, 0);
    FakeReq req2;
    init_fake_req(&req2, 15, RT_MAIN_FRAME, "https://example.org/hop2");
    assert(on_before_resource_load(&g_resource_request_handler, &browser.browser, &frame_hop1.frame, &req2.req, NULL) == RV_CONTINUE);
    init_fake_resp(&final_resp, 200, "text/html", "https://example.org/hop2");
    final_resp.hdr_keys[0] = "Cache-Control";
    final_resp.hdr_vals[0] = "public";
    final_resp.hdr_count = 1;
    assert(on_resource_response(&g_resource_request_handler, &browser.browser, &frame.frame, &req2.req, &final_resp.resp) == 0);
    assert(g_session.nav.cache_custody.has_no_store == 1);
    assert(g_session.nav.cache_custody.redirect_url_count == 1);
    assert(strcmp(g_session.nav.cache_custody.redirect_urls[0], "https://example.org/hop2") == 0);
    g_session.browser.handle = NULL;
    pleb_render_session_reset(&g_session);
}

int main(void) {
    pleb_init_cef_handlers();
    pleb_init_cef_app();
    test_conc_1_and_2();
    test_conc_3();
    test_tracked_req_hash_table_collisions_and_cap();
    test_schneier_2_oversized_console_rejected_before_utf8();
    test_schneier_4_diag_headers_captured_and_serialized();
    test_render_session_reset_clears_per_render_state_and_preserves_lifetime();
    test_lifecycle_timeout_stop_reset_stale_callbacks_pre_and_post_latch();
    test_lifecycle_same_url_retry_and_async_dns_fence();
    test_lifecycle_startup_about_blank_and_nav_url_matching();
    test_navigation_uses_cef_spec_without_relaxing_identity();
    test_cache_custody_multi_hop_and_multi_header();
    return 0;
}
"#;
    let src = dir.path().join("test_renderer_core.c");
    fs::write(&src, c_harness).unwrap();
    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");

    let use_asan = cc_supports_asan_ubsan(dir.path());
    if sanitizers_required() {
        assert!(
            use_asan,
            "ASan/UBSan toolchain required for renderer_core harness"
        );
    }
    let asan_bin = dir.path().join("test_renderer_core_asan");
    let mut cc_asan = std::process::Command::new("cc");
    cc_asan.args([
        "-std=c99",
        "-Wall",
        "-Wextra",
        "-Wno-unused-function",
        "-Werror",
        "-pthread",
    ]);
    if use_asan {
        cc_asan.args([
            "-fsanitize=address,undefined",
            "-fno-sanitize-recover=all",
            "-fno-omit-frame-pointer",
        ]);
    }
    let out_asan = cc_asan
        .arg("-I")
        .arg(dir.path())
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&asan_bin)
        .output()
        .expect("cc compiler must be available");
    assert!(
        out_asan.status.success(),
        "renderer_core ASan/UBSan compile failed:\n{}",
        String::from_utf8_lossy(&out_asan.stderr)
    );
    let mut run_asan = std::process::Command::new(&asan_bin);
    if use_asan {
        run_asan.env("UBSAN_OPTIONS", UBSAN_OPTIONS_VAL);
        if cfg!(target_os = "macos") {
            run_asan.env("ASAN_OPTIONS", "detect_leaks=0");
        }
    }
    let res_asan = run_asan.output().unwrap();
    assert!(
        res_asan.status.success(),
        "renderer_core ASan/UBSan failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&res_asan.stdout),
        String::from_utf8_lossy(&res_asan.stderr)
    );

    // GCC 11 TSan requests an address-space personality unavailable in
    // the standard ARM Linux build container. Probe a minimal program first,
    // then use the same compiler for the real test. Never retry a test failure.
    let compilers = if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        ["clang", "cc"]
    } else {
        ["cc", "clang"]
    };
    let tsan = compilers
        .into_iter()
        .find(|cc| cc_supports_tsan(dir.path(), cc));
    if sanitizers_required() {
        assert!(
            tsan.is_some(),
            "TSan runtime required for renderer_core concurrency harness (install libtsan or Clang with compiler-rt)"
        );
    }
    if let Some(compiler) = tsan {
        let tsan_bin = dir.path().join("test_renderer_core_tsan");
        let out_tsan = std::process::Command::new(compiler)
            .args([
                "-std=c99",
                "-Wall",
                "-Wextra",
                "-Wno-unused-function",
                "-Werror",
                "-pthread",
                "-fsanitize=thread",
                "-fno-omit-frame-pointer",
            ])
            .arg("-I")
            .arg(dir.path())
            .arg("-I")
            .arg(&cef_inc)
            .arg(&src)
            .arg("-o")
            .arg(&tsan_bin)
            .output()
            .expect("cc compiler must be available");
        assert!(
            out_tsan.status.success(),
            "renderer_core TSan compile failed:\n{}",
            String::from_utf8_lossy(&out_tsan.stderr)
        );
        let res_tsan = std::process::Command::new(&tsan_bin)
            .env("TSAN_OPTIONS", "halt_on_error=1:second_deadlock_stack=1")
            .output()
            .unwrap();
        assert!(
            res_tsan.status.success(),
            "renderer_core TSan failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&res_tsan.stdout),
            String::from_utf8_lossy(&res_tsan.stderr)
        );
    }
}
