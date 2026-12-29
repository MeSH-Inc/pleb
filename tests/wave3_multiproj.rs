mod common;

use common::{
    http_response, page_meta, page_text, test_runtime_config, McpTestClient, MockHttpResponse,
    MockHttpServer, PlebCmd, TempStateDir,
};
use pleb::context::{McpProfile, RuntimeContext};
use pleb::extract::{extract_document, ExtractOptions, FindTerms};
use pleb::fetch::{
    fetch_document, format_representation_line, format_representation_note, FetchOptions,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use url::Url;

fn sample_spec_html() -> &'static str {
    concat!(
        "<html><head><title>Widget Spec</title></head><body><main>",
        "<h1>Widget Spec</h1>",
        "<h2>Overview</h2><p>Compact industrial controller for edge telemetry.</p>",
        "<h2>Pricing</h2><p>Standard tier costs $49 per month with 5 seats.</p>",
        "<h2>Limits</h2><p>Maximum payload size is 256 KiB per request.</p>",
        "</main></body></html>"
    )
}

#[test]
fn format_representation_line_handles_mirror_identity_and_crlf() {
    assert_eq!(
        format_representation_line("https://docs.example.com/guide", None),
        None
    );
    assert_eq!(
        format_representation_line(
            "https://docs.example.com/guide",
            Some("https://docs.example.com/guide"),
        ),
        None
    );
    assert_eq!(
        format_representation_line(
            "https://docs.example.com/guide",
            Some("https://docs.example.com/guide.md"),
        ),
        Some("Representation: https://docs.example.com/guide.md (cite canonical URL)".to_string())
    );
    assert_eq!(
        format_representation_line(
            "https://docs.example.com/guide",
            Some("https://docs.example.com/guide\r\n.md"),
        ),
        Some(
            "Representation: https://docs.example.com/guide  .md (cite canonical URL)".to_string()
        )
    );
    assert_eq!(
        format_representation_line(
            "https://docs.example.com/a b",
            Some("https://docs.example.com/a\nb"),
        ),
        None
    );
    assert_eq!(
        format_representation_note("https://docs.example.com/guide", None),
        None
    );
    assert_eq!(
        format_representation_note(
            "https://docs.example.com/guide",
            Some("https://docs.example.com/guide"),
        ),
        None
    );
    assert_eq!(
        format_representation_note(
            "https://docs.example.com/guide",
            Some("https://docs.example.com/guide.md"),
        ),
        Some(
            "Mirror of https://docs.example.com/guide; fetch and cite canonical URL, not representation_url."
                .to_string()
        )
    );
    assert_eq!(
        format_representation_note(
            "https://docs.example.com/a\r\nb",
            Some("https://docs.example.com/a.md"),
        ),
        Some(
            "Mirror of https://docs.example.com/a  b; fetch and cite canonical URL, not representation_url."
                .to_string()
        )
    );
    let long_url = format!("https://docs.example.com/{}", "a".repeat(240));
    assert_eq!(
        format_representation_note(&long_url, Some("https://docs.example.com/guide.md")),
        Some(
            "Mirror representation; fetch and cite canonical final_url (or url), not representation_url."
                .to_string()
        )
    );
}

#[tokio::test]
async fn c2a_outline_plus_find_single_acquisition_digest_stability_and_non_regression() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let hits = Arc::new(AtomicUsize::new(0));
    let server = MockHttpServer::spawn({
        let hits = Arc::clone(&hits);
        move |req| match req.path.as_str() {
            "/spec" => {
                hits.fetch_add(1, Ordering::SeqCst);
                MockHttpResponse::html(sample_spec_html())
            }
            "/plain" => MockHttpResponse::ok(
                "text/plain; charset=utf-8",
                "Just prose without headings containing alpha token.",
            ),
            "/openapi.json" => MockHttpResponse::ok(
                "application/json",
                r#"{
                    "openapi": "3.1.0",
                    "info": { "title": "Widget API", "version": "1.0.0" },
                    "paths": {
                        "/widgets": {
                            "get": {
                                "summary": "List widgets",
                                "description": "Supports cursor token pagination-x9.",
                                "responses": { "200": { "description": "OK" } }
                            }
                        }
                    }
                }"#,
            ),
            _ => MockHttpResponse::raw(http_response("404 Not Found", "", &[], b"")),
        }
    })
    .await;

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(test_runtime_config(state.path())).unwrap();
    let spec_url = server.url("/spec");

    // 1. Combined outline + find performs exactly one origin acquisition.
    let combined_hit = fetch_document(
        &ctx,
        &spec_url,
        &FetchOptions {
            no_cache: true,
            extract: ExtractOptions {
                outline: true,
                find: FindTerms::new(["$49 per month".to_string(), "missing-clause".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        combined_hit.content.starts_with("## Outline\n"),
        "{}",
        combined_hit.content
    );
    assert!(
        combined_hit.content.contains("- # Widget Spec (")
            && combined_hit.content.contains("## Pricing")
            && combined_hit.content.contains("[#2]")
            && combined_hit.content.contains("\n\n## Matches\n")
            && combined_hit.content.contains("$49 per month")
            && combined_hit
                .content
                .contains("No matches for \"missing-clause\""),
        "{}",
        combined_hit.content
    );
    let fr = combined_hit.find_result.as_ref().unwrap();
    assert!(fr.complete);
    assert!(!fr.certified_absent);
    assert_eq!(fr.total_matches, 1);
    assert_eq!(
        fr.digest.as_deref(),
        Some(combined_hit.acquired_sha256.as_str())
    );
    assert_eq!(fr.terms.len(), 2);
    assert_eq!(fr.terms[0].total_matches, 1);
    assert!(!fr.terms[0].certified_absent);
    assert_eq!(fr.terms[1].total_matches, 0);
    assert!(fr.terms[1].certified_absent);
    assert!(combined_hit.next_offset.is_none());

    // 2. Non-regression: outline-only and find-only match identical digest and omit multi-projection framing.
    let outline_only = fetch_document(
        &ctx,
        &spec_url,
        &FetchOptions {
            no_cache: true,
            extract: ExtractOptions {
                outline: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(outline_only.acquired_sha256, combined_hit.acquired_sha256);
    assert!(outline_only.content.starts_with("- # Widget Spec ("));
    assert!(!outline_only.content.contains("## Outline\n"));
    assert!(outline_only.find_result.is_none());

    let find_only = fetch_document(
        &ctx,
        &spec_url,
        &FetchOptions {
            no_cache: true,
            extract: ExtractOptions {
                find: FindTerms::new(["$49 per month".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(find_only.acquired_sha256, combined_hit.acquired_sha256);
    assert!(!find_only.content.contains("## Outline\n"));
    assert!(!find_only.content.contains("## Matches\n"));
    assert_eq!(find_only.find_result.as_ref().unwrap().total_matches, 1);

    // 3. Headingless document emits no-headings comment + warning while preserving find certification.
    let plain = fetch_document(
        &ctx,
        &server.url("/plain"),
        &FetchOptions {
            no_cache: true,
            extract: ExtractOptions {
                outline: true,
                find: FindTerms::new(["absent-token".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(plain
        .content
        .contains("## Outline\n<!-- Document has no Markdown headings"));
    assert!(plain
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("no Markdown headings")));
    let plain_fr = plain.find_result.as_ref().unwrap();
    assert!(plain_fr.complete);
    assert!(plain_fr.certified_absent);

    // 4. OpenAPI spec does NOT collapse to outline-only before find runs.
    let openapi = fetch_document(
        &ctx,
        &server.url("/openapi.json"),
        &FetchOptions {
            no_cache: true,
            extract: ExtractOptions {
                outline: true,
                find: FindTerms::new(["pagination-x9".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        openapi.content.contains("## Outline\n"),
        "{}",
        openapi.content
    );
    assert!(
        openapi.content.contains("pagination-x9"),
        "{}",
        openapi.content
    );
    assert_eq!(openapi.find_result.as_ref().unwrap().total_matches, 1);
}

#[test]
fn c2a_outline_plus_find_respects_max_bytes_and_preserves_certification() {
    let mut html = String::from("<html><body><main><h1>Big Manual</h1>");
    for idx in 0..80 {
        html.push_str(&format!(
            "<h2>Section {idx:02} Detailed Heading Title</h2><p>Body paragraph {idx} with stable content.</p>"
        ));
    }
    html.push_str("</main></body></html>");
    let url = Url::parse("https://example.org/manual").unwrap();

    // Budget smaller than full outline: outline is bounded, find still certifies absence completely.
    let bounded = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            outline: true,
            find: FindTerms::new(["nonexistent-needle".to_string()]),
            max_bytes: Some(400),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        bounded.content.len() <= 400,
        "len={}",
        bounded.content.len()
    );
    assert!(bounded.truncated);
    assert!(bounded.content.contains("## Outline\n"));
    assert!(bounded.content.contains("\n\n## Matches\n"));
    assert!(bounded
        .content
        .contains("No matches for \"nonexistent-needle\""));
    let fr = bounded.find_result.as_ref().unwrap();
    assert!(fr.complete);
    assert!(fr.certified_absent);

    // Tiny budget <= framing + 16 degrades gracefully without panic or overflow.
    let tiny = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            outline: true,
            find: FindTerms::new(["nonexistent-needle".to_string()]),
            max_bytes: Some(32),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(tiny.content.len() <= 32, "len={}", tiny.content.len());
    assert!(tiny.truncated);
    assert!(tiny.find_result.as_ref().unwrap().certified_absent);
}

#[tokio::test]
async fn c2a_outline_plus_find_runs_hydration_guard_and_revokes_absence() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let hydration_blob = "x".repeat(16_000);
    let body = format!(
        r#"<html><head><title>SPA</title></head><body><main><h1>SPA</h1><p>Initial shell.</p></main><script id="__NEXT_DATA__" type="application/json">{{"data":"{hydration_blob}"}}</script></body></html>"#
    );
    let server = MockHttpServer::spawn(move |_req| MockHttpResponse::html(&body)).await;

    let state = TempStateDir::new();
    let mut cfg = test_runtime_config(state.path());
    cfg.cef_renderer_executable = Some(state.path().join("missing-cef"));
    let ctx = RuntimeContext::new(cfg).unwrap();

    let out = fetch_document(
        &ctx,
        &server.url("/app"),
        &FetchOptions {
            no_cache: true,
            extract: ExtractOptions {
                outline: true,
                find: FindTerms::new(["hydrated-price".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(out.content.contains("## Outline\n"));
    let fr = out.find_result.as_ref().unwrap();
    assert!(!fr.certified_absent, "{fr:?}");
    assert!(!fr.complete, "{fr:?}");
    assert!(
        out.warning
            .as_deref()
            .is_some_and(|w| w.contains("hydration payload")),
        "{:?}",
        out.warning
    );
}

#[tokio::test]
async fn c2a_and_c4c_mcp_and_cli_surfaces_cover_multiproj_and_mirror_urls() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let hits = Arc::new(AtomicUsize::new(0));
    let server = MockHttpServer::spawn({
        let hits = Arc::clone(&hits);
        move |req| match req.path.as_str() {
            "/spec" => {
                hits.fetch_add(1, Ordering::SeqCst);
                MockHttpResponse::html(sample_spec_html())
            }
            "/guide" => MockHttpResponse::html(
                r#"<html><head><title>Guide</title><link rel="alternate" type="text/markdown" href="/guide.md"></head><body><main><h1>Guide</h1><p>HTML fallback body.</p></main></body></html>"#,
            ),
            "/guide.md" => MockHttpResponse::ok(
                "text/markdown; charset=utf-8",
                "# Guide\n\nMirror markdown body with token zq-91.\n",
            ),
            "/old-guide" => MockHttpResponse::raw(http_response(
                "302 Found",
                "text/plain",
                &[("Location", "/guide")],
                b"",
            )),
            _ => MockHttpResponse::raw(http_response("404 Not Found", "", &[], b"")),
        }
    })
    .await;

    let state = TempStateDir::new();
    let spec_url = server.url("/spec");
    let guide_url = server.url("/guide");
    let guide_md_url = server.url("/guide.md");
    let old_guide_url = server.url("/old-guide");

    // 1. MCP Core structured (2025-06-18): outline + find works in one call, rejects invalid combos.
    let mut core_cfg = test_runtime_config(state.path());
    core_cfg.mcp_profile = McpProfile::Core;
    let mut core = McpTestClient::spawn_io(Arc::new(RuntimeContext::new(core_cfg).unwrap()));
    core.initialize(1, "2025-06-18").await;

    let resp = core
        .call_tool(
            2,
            "pleb_fetch",
            json!({"url": spec_url, "outline": true, "find": "$49 per month"}),
        )
        .await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    let meta = page_meta(&resp["result"]);
    let body = page_text(&resp["result"]);
    assert_eq!(meta["find_result"]["total_matches"], 1, "{meta}");
    assert!(
        body.contains("## Outline\n") && body.contains("## Matches\n"),
        "{body}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Invalid format combination still rejected (-32602).
    let bad = core
        .call_tool(
            3,
            "pleb_fetch",
            json!({"url": spec_url, "outline": true, "find": "x", "format": "text"}),
        )
        .await;
    assert_eq!(bad["error"]["code"], -32602, "{bad}");

    // Structured mirror fetch keeps canonical url/final_url distinct from representation_url
    // and emits representation_note; non-mirror fetch omits it.
    let non_mirror = core
        .call_tool(30, "pleb_fetch", json!({"url": spec_url}))
        .await;
    assert_eq!(non_mirror["result"]["isError"], false, "{non_mirror}");
    let nmeta = page_meta(&non_mirror["result"]);
    assert!(nmeta.get("representation_note").is_none(), "{nmeta}");

    let mirror = core
        .call_tool(4, "pleb_fetch", json!({"url": old_guide_url}))
        .await;
    assert_eq!(mirror["result"]["isError"], false, "{mirror}");
    let mmeta = page_meta(&mirror["result"]);
    assert_eq!(mmeta["url"], old_guide_url, "{mmeta}");
    assert_eq!(mmeta["final_url"], guide_url, "{mmeta}");
    assert_eq!(mmeta["representation_url"], guide_md_url, "{mmeta}");
    assert_eq!(
        mmeta["representation_note"],
        format!("Mirror of {guide_url}; fetch and cite canonical URL, not representation_url."),
        "{mmeta}"
    );

    // When url == final_url, lean_document_metadata drops final_url, yet representation_note
    // still names the canonical URL right alongside representation_url.
    let direct_mirror = core
        .call_tool(5, "pleb_fetch", json!({"url": guide_url}))
        .await;
    assert_eq!(direct_mirror["result"]["isError"], false, "{direct_mirror}");
    let dmeta = page_meta(&direct_mirror["result"]);
    assert_eq!(dmeta["url"], guide_url, "{dmeta}");
    assert!(dmeta.get("final_url").is_none(), "{dmeta}");
    assert_eq!(dmeta["representation_url"], guide_md_url, "{dmeta}");
    assert_eq!(
        dmeta["representation_note"],
        format!("Mirror of {guide_url}; fetch and cite canonical URL, not representation_url."),
        "{dmeta}"
    );
    core.shutdown().await.unwrap();

    // 2. MCP Full unstructured (2024-11-05): single + batch surface URL and Representation cue.
    let mut full_cfg = test_runtime_config(state.path());
    full_cfg.mcp_profile = McpProfile::Full;
    let mut full = McpTestClient::spawn_io(Arc::new(RuntimeContext::new(full_cfg).unwrap()));
    full.initialize(1, "2024-11-05").await;

    let legacy = full
        .call_tool(2, "pleb_fetch", json!({"url": guide_url}))
        .await;
    assert_eq!(legacy["result"]["isError"], false, "{legacy}");
    let legacy_text = legacy["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        legacy_text.contains(&format!(
            "URL: {guide_url}\nRepresentation: {guide_md_url} (cite canonical URL)"
        )),
        "{legacy_text}"
    );

    full.shutdown().await.unwrap();

    // 3. CLI `pleb fetch` plain stderr shows URL + Representation on mirror hits, and supports --outline --find.
    let cli_mirror = PlebCmd::new(state.path())
        .with_state_dir_flag()
        .env("PLEB_NO_DAEMON", "1")
        .args(["fetch", &guide_url])
        .output_async()
        .await;
    assert_eq!(cli_mirror.status.code(), Some(0));
    let cli_mirror_err = String::from_utf8_lossy(&cli_mirror.stderr);
    assert!(
        cli_mirror_err.contains(&format!("URL: {guide_url}"))
            && cli_mirror_err.contains(&format!(
                "Representation: {guide_md_url} (cite canonical URL)"
            )),
        "{cli_mirror_err}"
    );

    let cli_multi = PlebCmd::new(state.path())
        .with_state_dir_flag()
        .env("PLEB_NO_DAEMON", "1")
        .args(["fetch", "--outline", "--find", "256 KiB", &spec_url])
        .output_async()
        .await;
    assert_eq!(cli_multi.status.code(), Some(0));
    let cli_multi_out = String::from_utf8_lossy(&cli_multi.stdout);
    assert!(
        cli_multi_out.contains("## Outline\n") && cli_multi_out.contains("256 KiB"),
        "{cli_multi_out}"
    );
}
