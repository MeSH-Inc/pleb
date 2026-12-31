#[path = "common/state_dir.rs"]
mod state_dir;

use pleb::classify::{classify_response, ResponseClassification};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::extract::RevealPolicy;
use pleb::fetch::{fetch_document, ContentOutcome, FetchOptions};
use pleb::policy::RenderMode;
use state_dir::TempStateDir;
use std::fs;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn w1a_skeleton_and_reactive_binding_guards_and_inverse_controls() {
    let prose = "Detailed documentation covering quotas, billing cycles, and supported regions. "
        .repeat(12);
    let classify = |body: &str| classify_response(200, true, body);

    // Positive: plain div aria-busy + data-skeleton, 2 non-nested plain busy containers, 4 empty x-text.
    let data_skeleton = format!(
        "<html><body><main><h1>Plans</h1><p>{prose}</p>\
         <div aria-busy=\"true\" data-skeleton=\"true\">Loading</div>\
         </main><script src=\"/app.js\"></script></body></html>"
    );
    assert!(matches!(
        classify(&data_skeleton),
        ResponseClassification::JavaScriptShell { .. }
    ));

    let two_plain_busy = format!(
        "<html><body><main><h1>Plans</h1><p>{prose}</p>\
         <div aria-busy=\"true\">Loading A</div>\
         <section aria-busy=\"true\">Loading B</section>\
         </main><script src=\"/app.js\"></script></body></html>"
    );
    assert!(matches!(
        classify(&two_plain_busy),
        ResponseClassification::JavaScriptShell { .. }
    ));

    let empty_alpine = format!(
        "<html><body><main><h1>Military</h1><p>{prose}</p>\
         <span x-text=\"a\"></span><span x-text=\"b\"></span>\
         <span x-text=\"c\"></span><span x-text=\"d\"></span>\
         </main><script src=\"/alpine.js\"></script></body></html>"
    );
    assert!(matches!(
        classify(&empty_alpine),
        ResponseClassification::JavaScriptShell { .. }
    ));

    // Inverse guards: must all remain Ok.
    let shimmer_only = format!(
        "<html><body><main><h1>Docs</h1><p>{prose}</p>\
         <div class=\"shimmer\">Decorative badge</div>\
         </main><script src=\"/app.js\"></script></body></html>"
    );
    assert_eq!(classify(&shimmer_only), ResponseClassification::Ok);

    let single_plain_busy = format!(
        "<html><body><main><h1>Docs</h1><p>{prose}</p>\
         <div aria-busy=\"true\">Refreshing widget</div>\
         </main><script src=\"/app.js\"></script></body></html>"
    );
    assert_eq!(classify(&single_plain_busy), ResponseClassification::Ok);

    let nested_plain_busy = format!(
        "<html><body><main><h1>Docs</h1><p>{prose}</p>\
         <div aria-busy=\"true\"><div aria-busy=\"true\">Inner</div></div>\
         </main><script src=\"/app.js\"></script></body></html>"
    );
    assert_eq!(classify(&nested_plain_busy), ResponseClassification::Ok);

    let busy_in_code = format!(
        "<html><body><main><h1>Docs</h1><p>{prose}</p>\
         <pre><code><div aria-busy=\"true\" data-skeleton=\"true\">Example</div></code></pre>\
         </main><script src=\"/app.js\"></script></body></html>"
    );
    assert_eq!(classify(&busy_in_code), ResponseClassification::Ok);

    let excluded_reactive = format!(
        "<html><body><main><h1>Docs</h1><p>{prose}</p></main>\
         <footer><span x-text=\"a\"></span><span x-text=\"b\"></span></footer>\
         <nav><span x-text=\"c\"></span></nav>\
         <template><span x-text=\"d\"></span></template>\
         <script src=\"/alpine.js\"></script></body></html>"
    );
    assert_eq!(classify(&excluded_reactive), ResponseClassification::Ok);

    let reactive_without_js = format!(
        "<html><body><main><h1>Static</h1><p>{prose}</p>\
         <span x-text=\"a\"></span><span x-text=\"b\"></span>\
         <span x-text=\"c\"></span><span x-text=\"d\"></span>\
         </main></body></html>"
    );
    assert_eq!(classify(&reactive_without_js), ResponseClassification::Ok);

    // Half-populated reactive bindings stay Ok unrendered (50% empty < 60% -> Ok); 75% empty flags shell.
    let half_populated = format!(
        "<html><body><main><h1>Plans</h1><p>{prose}</p>\
         <span x-text=\"a\">Alpha</span><span x-text=\"b\">Beta</span>\
         <span x-text=\"c\"></span><span x-text=\"d\"></span>\
         </main><script src=\"/alpine.js\"></script></body></html>"
    );
    assert_eq!(classify(&half_populated), ResponseClassification::Ok);
    let mostly_empty = format!(
        "<html><body><main><h1>Plans</h1><p>{prose}</p>\
         <span x-text=\"a\">Alpha</span><span x-text=\"b\"></span>\
         <span x-text=\"c\"></span><span x-text=\"d\"></span>\
         </main><script src=\"/alpine.js\"></script></body></html>"
    );
    assert!(matches!(
        classify(&mostly_empty),
        ResponseClassification::JavaScriptShell { .. }
    ));
}

#[test]
fn w1a_find_caution_schema_enum_remains_closed() {
    // Exhaustive match guarantees compile-time failure if any variant is added.
    let name = |c: pleb::extract::FindCaution| match c {
        pleb::extract::FindCaution::PatternSyntax => "pattern_syntax",
        pleb::extract::FindCaution::OutsideScope => "outside_scope",
    };
    assert_eq!(
        name(pleb::extract::FindCaution::PatternSyntax),
        "pattern_syntax"
    );
    assert_eq!(
        name(pleb::extract::FindCaution::OutsideScope),
        "outside_scope"
    );

    let schema = schemars::schema_for!(pleb::extract::FindCaution);
    let json = serde_json::to_value(schema).unwrap();
    let mut vals: Vec<String> = if let Some(arr) = json["enum"].as_array() {
        arr.iter().map(|v| v.as_str().unwrap().to_owned()).collect()
    } else if let Some(one_of) = json["oneOf"].as_array() {
        one_of
            .iter()
            .map(|v| v["const"].as_str().unwrap().to_owned())
            .collect()
    } else {
        panic!("unexpected FindCaution schema: {json}");
    };
    vals.sort();
    assert_eq!(vals, vec!["outside_scope", "pattern_syntax"]);
}

#[cfg(unix)]
#[tokio::test]
async fn w1a_hydration_find_guard_respects_public_only_and_explicit_cronet() {
    use std::os::unix::fs::PermissionsExt;

    let hero = "Compare plans and review billing FAQ details. ".repeat(20);
    let blob = "x".repeat(12_000);
    let pricing_html = format!(
        "<html><head><title>Pricing</title></head><body><h1>Plans</h1><p>{hero}</p>\
         <script>window.initData = {{\"plans\":\"{blob}\"}};</script>\
         <script src=\"/app.js\"></script></body></html>"
    );
    let support_html = format!(
        "<html><head><title>Support</title></head><body><main><h1>FAQ</h1><p>{hero}</p></main>\
         <script>(function(){{'use strict';var BUNDLE = \"{blob}\";}})();</script></body></html>"
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (p, s) = (pricing_html.clone(), support_html.clone());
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
                let body = if path == "/pricing" { p } else { s };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let mock_cef = state.path().join("mock-pleb-renderer");
    let cef_calls = state.path().join("cef-calls.txt");
    let platform = pleb::transport::cef::expected_platform_sandbox();
    let script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "# PLEB_RENDERER_PROTOCOL=v6-meta\n",
            "# PLEB_RENDERER_SANDBOX=sandbox-v1\n",
            "# PLEB_RENDERER_POLICY=egress-v2\n",
            "# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
            "import json, sys\n",
            "open({cef_calls:?}, 'a').write('spawn\\n')\n",
            "sys.stdout.write(json.dumps({{'ready': True, 'protocol': 'v6-meta', 'sandbox_capability': 'sandbox-v1', 'policy_revision': 'egress-v2', 'lifecycle_capability': 'lifecycle-v2', 'renderer_sandbox': {{'verified': True, 'platform': {platform:?}, 'detail': 'mock'}}, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "sys.stdout.flush()\n",
            "for raw in sys.stdin:\n",
            "    req = json.loads(raw)\n",
            "    open({cef_calls:?}, 'a').write('render\\n')\n",
            "    html = b'<html><head><title>Pricing</title></head><body><main><h1>Plans</h1><p>Starter price is $127.50 per month.</p></main></body></html>'\n",
            "    hdr = {{'status_code': 200, 'final_url': req['url'], 'html_bytes': len(html), 'error': None, 'error_kind': None, 'cache_custody': {{'complete': True, 'has_no_store': False, 'has_set_cookie': False, 'redirect_urls': []}}}}\n",
            "    sys.stdout.buffer.write((json.dumps(hdr) + '\\n').encode('utf-8'))\n",
            "    sys.stdout.buffer.write(html)\n",
            "    sys.stdout.buffer.flush()\n",
        ),
        cef_calls = cef_calls.display().to_string(),
        platform = platform,
    );
    fs::write(&mock_cef, script).unwrap();
    fs::set_permissions(&mock_cef, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            cef_renderer_executable: Some(mock_cef),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap(),
    );

    let find_opts = |render, public_only| {
        let mut opts = FetchOptions {
            render,
            no_cache: true,
            public_only,
            ..Default::default()
        };
        opts.extract.reveal = RevealPolicy::None;
        opts.extract.find = pleb::extract::FindTerms::new(["127.50".to_string()]);
        opts
    };

    // 1. Explicit --render cronet on large-hydration pricing miss: NO CEF spawn, certification revoked.
    let explicit = fetch_document(
        &ctx,
        &format!("http://{addr}/pricing"),
        &find_opts(RenderMode::Cronet, false),
    )
    .await
    .unwrap();
    assert_eq!(explicit.content_outcome, ContentOutcome::Complete);
    let fr = explicit.find_result.unwrap();
    assert!(!fr.complete && !fr.certified_absent && !fr.terms[0].certified_absent);
    assert!(
        explicit
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("render=\"cef\"") && w.contains("--render cef")),
        "{:?}",
        explicit.warning
    );
    assert!(!cef_calls.exists(), "explicit cronet must never spawn CEF");

    // 2. Ordinary static support page (high JS ratio, no hydration payload): NO CEF, stays certified_absent.
    let support = fetch_document(
        &ctx,
        &format!("http://{addr}/support"),
        &find_opts(RenderMode::Auto, false),
    )
    .await
    .unwrap();
    assert_eq!(support.content_outcome, ContentOutcome::Complete);
    let sfr = support.find_result.unwrap();
    assert!(sfr.complete && sfr.certified_absent && sfr.terms[0].certified_absent);
    assert!(support.warning.is_none(), "{:?}", support.warning);
    assert!(!cef_calls.exists(), "static support must never spawn CEF");

    // 3. public_only: true on large-hydration pricing miss: rejected as non-public for loopback,
    //    AND when tested against a public-only-eligible guard (or pinned below), never spawns CEF.
    let public_only_err = fetch_document(
        &ctx,
        &format!("http://{addr}/pricing"),
        &find_opts(RenderMode::Auto, true),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(public_only_err, pleb::fetch::FetchError::InvalidUrl(_)),
        "public_only must reject loopback target before touching CEF: {public_only_err:?}"
    );
    assert!(!cef_calls.exists(), "public_only must never spawn CEF");

    // 4. Pinned expected_sha256 on large-hydration miss: NO CEF spawn AND warning omits impossible render="cef".
    let initial = fetch_document(
        &ctx,
        &format!("http://{addr}/pricing"),
        &FetchOptions {
            render: RenderMode::Cronet,
            no_cache: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut pinned_opts = find_opts(RenderMode::Auto, false);
    pinned_opts.expected_sha256 = Some(initial.acquired_sha256.parse().unwrap());
    let pinned = fetch_document(&ctx, &format!("http://{addr}/pricing"), &pinned_opts)
        .await
        .unwrap();
    let pfr = pinned.find_result.unwrap();
    assert!(!pfr.complete && !pfr.certified_absent);
    assert!(
        pinned
            .warning
            .as_deref()
            .is_some_and(|w| !w.contains("render=\"cef\"") && w.contains("unavailable")),
        "{:?}",
        pinned.warning
    );
    assert!(
        !cef_calls.exists(),
        "pinned fetch must never spawn CEF on find-miss"
    );

    // 5. Positive control: permitted RenderMode::Auto (public_only=false, unpinned) DOES escalate
    //    to the mock CEF renderer and finds the hydrated value.
    let rendered = fetch_document(
        &ctx,
        &format!("http://{addr}/pricing"),
        &find_opts(RenderMode::Auto, false),
    )
    .await
    .unwrap();
    assert_eq!(rendered.strategy, "cef");
    assert!(rendered.escalated);
    assert!(rendered.content.contains("127.50"), "{}", rendered.content);
    assert!(rendered.find_result.unwrap().total_matches > 0);
    let log = fs::read_to_string(&cef_calls).unwrap_or_default();
    assert!(
        log.contains("render\n"),
        "expected mock CEF render: {log:?}"
    );

    srv.abort();
}
