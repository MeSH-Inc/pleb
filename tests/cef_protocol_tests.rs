mod common;

#[cfg(unix)]
use common::write_executable;
use common::TempStateDir;

use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::fetch::{fetch_document, FetchError, FetchOptions};
use pleb::policy::RenderMode;
use pleb::transport::cef::{
    expected_platform_sandbox, find_renderer_in, probe_renderer_binary, probe_renderer_in,
    CefProtocolError, CefRenderOptions, CefRenderer, CefSandboxError, CefStartupError,
    CefStartupFailureKind, CefTimeoutError, RendererProbe, EXPECTED_PROTOCOL,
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
# PLEB_RENDERER_POLICY=egress-v1
import json, sys

args_log = {log_path:?}
with open(args_log, "a") as f:
    f.write("ARGS=" + json.dumps(sys.argv[1:]) + "\n")

sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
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
            .record(&pleb::policy::SiteCache::key(&docs), "cef", 10);
        assert!(ctx
            .page_cache
            .store(
                ctx.page_cache.current_generation(),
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
# PLEB_RENDERER_POLICY=egress-v1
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
        "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\nexit 0\n",
    );

    let renderer = CefRenderer::new_direct(empty_state.path().to_path_buf(), None, false)
        .with_renderer_executable(Some(custom_bin.clone()));
    assert_eq!(renderer.renderer_path(), Some(custom_bin.clone()));
    assert_eq!(renderer.probe(), RendererProbe::Ready(custom_bin));
}

#[test]
fn c_protocol_header_parses_escapes_surrogates_and_clamps_timeouts() {
    let c_harness = r#"
#include <assert.h>
#include <stdio.h>
#include <string.h>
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
    rewind(tmp);

    char* rline = NULL;
    int too_long = 0;
    assert(pleb_read_line(tmp, &rline, PLEB_MAX_REQUEST_LINE_BYTES, &too_long) == 1);
    assert(too_long == 0 && strstr(rline, "\"ready\":true") != NULL);
    assert(strstr(rline, "\"sandbox_capability\":\"sandbox-v1\"") != NULL);
    assert(strstr(rline, "\"policy_revision\":\"egress-v1\"") != NULL);
    assert(strstr(rline, "\"verified\":true") != NULL);
    assert(strstr(rline, "\"platform\":\"macos_seatbelt\"") != NULL);
    free(rline);

    assert(pleb_read_line(tmp, &rline, PLEB_MAX_REQUEST_LINE_BYTES, &too_long) == 1);
    assert(too_long == 0 && strstr(rline, "\"html_bytes\":9") != NULL && strstr(rline, "a\\\"b") != NULL);
    free(rline);

    // Consume the 9 raw HTML bytes before reading the error response line.
    char raw_html[10] = {0};
    assert(fread(raw_html, 1, 9, tmp) == 9);
    assert(strcmp(raw_html, "<b>hi</b>") == 0);

    assert(pleb_read_line(tmp, &rline, PLEB_MAX_REQUEST_LINE_BYTES, &too_long) == 1);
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
    generate_reveal_header(dir.path());
    let status = std::process::Command::new("cc")
        .arg("-std=c99")
        .arg("-Wall")
        .arg("-Wextra")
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
        b"#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\n",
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
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }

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
    generate_reveal_header(dir.path());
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
    let out = std::process::Command::new("node")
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
    let helper_core = fs::read_to_string(root.join("cef/helper_core.h")).unwrap();
    assert!(
        renderer_mac.contains("--use-mock-keychain")
            && renderer_mac.contains("--password-store=basic")
            && renderer_mac.contains("cef_initialize(&main_args, &settings, &g_app, NULL)"),
        "cef/renderer.m must pass --use-mock-keychain, --password-store=basic, and &g_app to prevent headless macOS Keychain hangs"
    );
    assert!(
        renderer_linux.contains("--password-store=basic")
            && renderer_linux.contains("cef_initialize(&main_args, &settings, &g_app, NULL)"),
        "cef/renderer_linux.c must pass --password-store=basic and &g_app to prevent headless keyring hangs"
    );
    assert!(
        renderer_core.contains("on_before_command_line_processing")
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
        "cef/renderer_core.h must enforce keyring isolation, zero-egress suppression, verified pref names, feature merging, and disk cache cap"
    );
    assert!(
        cef_mac.contains("PLEB_RENDERER_POLICY=") && cef_linux.contains("PLEB_RENDERER_POLICY="),
        "macOS and Linux CEF installers must enforce PLEB_RENDERER_POLICY marker parity"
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
        !cef_rs.contains("Command::new(\"Xvfb\")") && !cef_rs.contains("cmd.env(\"DISPLAY\", \":99\")"),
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
#[tokio::test]
#[ignore = "requires installed v6-meta CEF renderer; run explicitly via --ignored"]
async fn live_cef_renderer_cold_start_static_and_spa_hydration() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let renderer_path = std::env::var_os("PLEB_CEF_RENDERER")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            find_renderer_in(&home.join(".pleb"))
        })
        .expect(
            "installed v6-meta CEF renderer not found; build with `bash scripts/install-cef-mac.sh --force` or set PLEB_CEF_RENDERER",
        );
    assert_eq!(
        probe_renderer_binary(&renderer_path),
        RendererProbe::Ready(renderer_path.clone()),
        "installed renderer at {} must match {EXPECTED_PROTOCOL}",
        renderer_path.display()
    );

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
        .with_renderer_executable(Some(renderer_path));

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
    generate_reveal_header(dir.path());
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

fn generate_reveal_header(directory: &Path) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let header = directory.join("reveal_script.h");
    let status = std::process::Command::new("python3")
        .arg(root.join("scripts/generate-reveal-header.py"))
        .arg(root.join("cef/reveal_script.js"))
        .arg(&header)
        .status()
        .expect("Python 3 must be available");
    assert!(status.success(), "reveal header generation failed");
    header
}

#[test]
fn reveal_script_js_and_header_stay_in_exact_parity() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw_js = fs::read_to_string(root.join("cef/reveal_script.js")).unwrap();
    let dir = TempStateDir::new();
    let header = fs::read_to_string(generate_reveal_header(dir.path())).unwrap();
    let literals = header
        .strip_prefix("#pragma once\n\nstatic const char PLEB_REVEAL_SCRIPT_JS[] =\n")
        .and_then(|array| array.strip_suffix(";\n"))
        .expect("generated C array");
    let reconstructed: String = literals
        .lines()
        .map(|line| serde_json::from_str::<String>(line).expect("valid JSON string literal"))
        .collect();
    assert_eq!(
        reconstructed, raw_js,
        "generated header must match cef/reveal_script.js byte-for-byte"
    );
}

#[test]
fn node_vm_harness_verifies_reveal_scroll_security_and_nav_guards() {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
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
    let out = std::process::Command::new("node")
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

    // 1b. Legacy v6-meta + sandbox-v1 binary missing PLEB_RENDERER_POLICY=egress-v1 is also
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
        "pre-egress-v1 binary must never be launched"
    );

    // 2. Malformed / contradictory / wrong-platform / oversized banners fail with CefProtocolError,
    //    exactly 1 launch, and 0 URLs written.
    let wrong_platform = if expected_platform_sandbox() == "macos_seatbelt" {
        "linux_namespace_seccomp"
    } else {
        "macos_seatbelt"
    };
    let oversized = format!(
        "{{\"ready\":true,\"protocol\":\"v6-meta\",\"sandbox_capability\":\"sandbox-v1\",\"policy_revision\":\"egress-v1\",\"renderer_sandbox\":{{\"verified\":true,\"platform\":\"{}\",\"detail\":\"{}\"}}}}",
        expected_platform_sandbox(),
        "x".repeat(70 * 1024)
    );
    let protocol_cases = [
        (
            "missing_policy_revision",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
                expected_platform_sandbox()
            ),
        ),
        (
            "missing_sandbox_evidence",
            r#"{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1"}"#.to_string(),
        ),
        (
            "contradictory_unverified",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1","renderer_sandbox":{{"verified":false,"platform":"{}"}}}}"#,
                expected_platform_sandbox()
            ),
        ),
        (
            "wrong_platform",
            format!(
                r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1","renderer_sandbox":{{"verified":true,"platform":"{wrong_platform}"}}}}"#
            ),
        ),
        (
            "unknown_error_kind",
            r#"{"ready":false,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1","error":"boom","error_kind":"mystery_kind"}"#.to_string(),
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
# PLEB_RENDERER_POLICY=egress-v1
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
# PLEB_RENDERER_POLICY=egress-v1
import json, sys
with open({launch_log:?}, "a") as f:
    f.write("launch\n")
sys.stderr.write("seatbelt policy denied\n")
sys.stderr.flush()
sys.stdout.write(json.dumps({{
    "ready": False,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v1",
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
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\necho launch >> {:?}\necho 'missing dylib diagnostic' >&2\nexit 42\n",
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
# PLEB_RENDERER_POLICY=egress-v1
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
        r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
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
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\nprintf '%s\\n' '{}'\nwhile IFS= read -r _line; do\n  printf '%s\\n' '{}'\n  printf '%s' '{}'\ndone\n",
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

#[tokio::test]
#[ignore = "requires built local ~/.pleb/cef renderer"]
async fn live_cef_renderer_blocks_imds_ssrf_redirect() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
    let renderer = CefRenderer::new_direct(state.path().to_path_buf(), None, false);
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
        r#"{{"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","policy_revision":"egress-v1","renderer_sandbox":{{"verified":true,"platform":"{}","detail":"mock"}}}}"#,
        platform
    );

    // 1. Oversized html_bytes returns typed ResponseTooLargeError (not untyped Network error).
    let dir_big = state_dir_with_cef();
    let bin_big = dir_big.path().join("cef/pleb-renderer");
    let big_hdr = r#"{"status_code":200,"final_url":"https://example.com/big","html_bytes":134217728,"meta_bytes":0,"error":null,"error_kind":null}"#;
    write_executable(
        &bin_big,
        &format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\nprintf '%s\\n' '{}'\nIFS= read -r _line\nprintf '%s\\n' '{}'\n",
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
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\necho launch >> {:?}\nprintf '%s\\n' '{}'\nwhile IFS= read -r _line; do\n  printf '%s\\n' '{}'\ndone\n",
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
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\ntouch {:?}\nexit 1\n",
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
