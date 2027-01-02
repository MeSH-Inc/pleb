//! Wave 1 (`docs/89` Track 1) verification suite:
//! - Exact HTML DOM `NodeId`, Markdown slug, PDF `page_starts`, and raw-source `#L10-L20` window-starts
//! - Document-absolute `next_offset` continuation, enclosing heading context, and `sections_cue` visibility
//! - Inverse/adversarial guards (piped/unbounded stdout whole, landmark wrappers, zero secret echo,
//!   evidence/canonical isolation, scanned Page 4 never matching Page 40)
//! - Hermetic loopback multi-anchor `search --read-bytes` single-fetch grouping and domain diversity

mod common;

use common::{build_minimal_text_pdf, MockHttpResponse, MockHttpServer, TempStateDir};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::extract::pdf::extract_pdf_supervised;
use pleb::extract::{
    extract_document, format_fragment_cue, parse_url_fragment, wrap_raw_code_document,
    CanonicalExtractOptions, ExtractOptions, ExtractionScope, FragmentParse, FragmentTarget,
    OutputFormat,
};
use pleb::fetch::{
    acquire_public_representation_for_evidence, fetch_document, project_representation_offline,
    BatchItemResult, FetchOptions, PublicFetchRequest,
};
use pleb::policy::SourceMode;
use pleb::search::read::{
    execute_search_read_requests, prepare_search_read_requests, SearchReadPlan,
};
use pleb::search::SearchResult;
use pleb::surface::Surface;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use url::Url;

fn html_page_fixture() -> String {
    let filler = "Background prose filling out the opening section cleanly. ".repeat(250);
    format!(
        r##"<!doctype html>
<html>
<head><title>Reference Manual</title></head>
<body>
<main id="main-content">
  <h1>Reference Manual</h1>
  <p>{filler}</p>
  <section id="errors">
    <h2>Error Handling</h2>
    <p>Error handling explains retryable versus terminal codes in detail.</p>
    <p>{filler}</p>
  </section>
  <h2 id="configuration"><a class="headerlink" id="install" href="#configuration">#</a>Configuration</h2>
  <p>Configure timeouts and concurrency via environment variables.</p>
  <dl>
    <dt id="json.dumps"><code>json.dumps(obj, *, indent=None)</code></dt>
    <dd>Serialize obj to a JSON formatted str with deterministic key ordering.</dd>
  </dl>
  <h2 id="user-content-quick-start">Quick Start</h2>
  <p>Install the binary and run your first command.</p>
  <h2 id="Array_(data_structure)">Array (data structure)</h2>
  <p>Contiguous memory elements indexed by position.</p>
  <h2 id="概要">概要</h2>
  <p>日本語セクションの本文テキスト。</p>
  <table>
    <tr><td id="cell-target">Cell inside table</td></tr>
  </table>
</main>
</body>
</html>"##
    )
}

#[test]
fn html_anchors_jump_with_document_absolute_next_offset_and_keep_sections_cue() {
    let html = html_page_fixture();
    let url = Url::parse("https://docs.example.org/manual").unwrap();
    let full_doc = extract_document(&html, &url, Some("text/html"), &ExtractOptions::default())
        .expect("baseline full extraction");

    // 1. `<section id="errors">` jumps straight to `## Error Handling`.
    let err_doc = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(400),
            fragment: Some(FragmentTarget::Anchor("errors".into())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(err_doc.fragment_matched.as_deref(), Some("errors"));
    assert!(err_doc.truncated);
    assert!(
        err_doc.content.starts_with("## Error Handling"),
        "expected section jump at heading: {}",
        err_doc.content
    );
    assert!(
        err_doc.slice_origin.start_offset > 0,
        "expected non-zero document-absolute start offset"
    );
    assert_eq!(err_doc.slice_origin.total_bytes, full_doc.content.len());
    // Sections cue remains enabled on auto-fragment jumps so sibling headings stay visible.
    let cue = ExtractOptions {
        max_bytes: Some(400),
        fragment: Some(FragmentTarget::Anchor("errors".into())),
        ..Default::default()
    }
    .sections_cue(
        err_doc.pre_slice_sections.as_ref(),
        &err_doc.content,
        Surface::McpFetch,
    );
    assert!(
        cue.is_some(),
        "sections_cue must remain visible on auto-fragment jumps"
    );

    // 2. Document-absolute `next_offset` resumes seamlessly without fragment coordinate drift.
    let next = err_doc
        .next_offset
        .expect("bounded jump before EOF must emit document-absolute next_offset");
    assert!(next > err_doc.slice_origin.start_offset);
    let cont_doc = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            offset: next,
            max_bytes: Some(400),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        full_doc.content[next..].starts_with(
            cont_doc
                .content
                .strip_suffix("\n\n[... truncated]")
                .unwrap_or(&cont_doc.content)
        ),
        "continuation offset must align identically with full document"
    );

    // 3. Sphinx `<dt id="json.dumps">` preserves enclosing `## Configuration` heading context
    //    via `prefix_bytes` without shifting document-absolute coordinates.
    let dt_doc = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(600),
            fragment: Some(FragmentTarget::Anchor("json.dumps".into())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(dt_doc.fragment_matched.as_deref(), Some("json.dumps"));
    assert!(dt_doc.truncated);
    assert!(
        dt_doc.content.starts_with("## Configuration\n\n"),
        "sub-block <dt> jump should retain enclosing heading context: {}",
        dt_doc.content
    );
    assert!(dt_doc.content.contains("json.dumps(obj, *, indent=None)"));
    assert!(dt_doc.slice_origin.prefix_bytes > 0);
    if let Some(next_dt) = dt_doc.next_offset {
        assert!(full_doc.content.is_char_boundary(next_dt));
        assert!(next_dt > dt_doc.slice_origin.start_offset);
    }

    // 4. GitHub `user-content-quick-start`, `.headerlink` inline anchor (`#install`),
    //    Wikipedia parentheses (`#Array_(data_structure)`), and Unicode (`#概要`).
    for (frag, expected_substring) in [
        ("quick-start", "## Quick Start"),
        ("install", "## Configuration"),
        ("Array_(data_structure)", "## Array (data structure)"),
        ("概要", "## 概要"),
    ] {
        let doc = extract_document(
            &html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                max_bytes: Some(500),
                fragment: Some(FragmentTarget::Anchor(frag.into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            doc.fragment_matched.as_deref(),
            Some(frag),
            "expected match for #{frag}"
        );
        assert!(
            doc.content.contains(expected_substring),
            "expected {expected_substring:?} for #{frag}, got {}",
            doc.content
        );
    }

    // 5. Anchor inside a table cell is safely withheld (returns from start with generic warning).
    let table_cell_doc = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: Some(400),
            fragment: Some(FragmentTarget::Anchor("cell-target".into())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(table_cell_doc.fragment_matched, None);
    assert!(table_cell_doc.content.starts_with("# Reference Manual"));
    assert_eq!(
        table_cell_doc.warning.as_deref(),
        Some("Requested URL fragment not found; returning document from start.")
    );
}

#[test]
fn unbounded_and_full_scope_and_landmark_fragments_preserve_whole_document() {
    let html = html_page_fixture();
    let url = Url::parse("https://docs.example.org/manual").unwrap();
    let baseline =
        extract_document(&html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();

    // Unbounded (`max_bytes: None`, e.g. piped/redirected CLI stdout) delivers full document from 0.
    let piped = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            max_bytes: None,
            fragment: Some(FragmentTarget::Anchor("errors".into())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(piped.fragment_matched, None);
    assert!(!piped.truncated);
    assert_eq!(piped.content, baseline.content);
    assert!(piped.warning.is_none());

    // `ExtractionScope::Full` never auto-jumps even when bounded.
    let full_scope = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            max_bytes: Some(500),
            fragment: Some(FragmentTarget::Anchor("errors".into())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(full_scope.fragment_matched, None);
    assert!(full_scope.content.starts_with("# Reference Manual"));

    // Landmark wrapper (`#main-content`) parses as `IgnoredLandmark`, starting from byte 0 silently.
    assert_eq!(
        parse_url_fragment(Some("main-content")),
        FragmentParse::IgnoredLandmark
    );

    // Non-Markdown formats ignore fragments completely.
    let text_doc = extract_document(
        &html,
        &url,
        Some("text/html"),
        &ExtractOptions {
            format: OutputFormat::Text,
            max_bytes: Some(400),
            fragment: Some(FragmentTarget::Anchor("errors".into())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(text_doc.fragment_matched, None);

    // Surface-aware cue never leaks CLI flags (`--outline`) into MCP.
    let mcp_cue = format_fragment_cue("errors", baseline.slice_origin, Surface::McpFetch);
    assert!(!mcp_cue.contains("--outline"));
    assert!(mcp_cue.contains("expected_sha256"));
    let cli_cue = format_fragment_cue("errors", baseline.slice_origin, Surface::CliFetch);
    assert!(cli_cue.contains("--outline"));
}

#[test]
fn raw_forge_code_source_line_fragment_reopens_fence_and_preserves_document_offsets() {
    let mut lines = Vec::new();
    for i in 1..=80 {
        lines.push(format!("fn line_{i:02}() -> usize {{ {i} }}"));
    }
    let code = lines.join("\n");
    let full =
        wrap_raw_code_document("lib.rs", &code, Some("rust"), &ExtractOptions::default()).unwrap();

    let jumped = wrap_raw_code_document(
        "lib.rs",
        &code,
        Some("rust"),
        &ExtractOptions {
            max_bytes: Some(320),
            fragment: Some(FragmentTarget::SourceLines { start: 30, end: 35 }),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(jumped.fragment_matched.as_deref(), Some("L30-L35"));
    assert!(jumped.truncated);
    assert!(
        jumped.content.starts_with("```rust\n"),
        "expected reopened rust fence: {}",
        jumped.content
    );
    // 3 lines of leading context before line 30 -> starts at line 27.
    assert!(jumped.content.contains("fn line_27()"));
    assert!(jumped.content.contains("fn line_30()"));
    let next = jumped
        .next_offset
        .expect("bounded source jump should produce document-absolute next_offset");
    assert!(full.content.is_char_boundary(next));
    assert!(next > jumped.slice_origin.start_offset);

    // Out-of-range line number falls back to start with warning.
    let oob = wrap_raw_code_document(
        "lib.rs",
        &code,
        Some("rust"),
        &ExtractOptions {
            max_bytes: Some(320),
            fragment: Some(FragmentTarget::SourceLines {
                start: 500,
                end: 505,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(oob.fragment_matched, None);
    assert!(oob.content.starts_with("# lib.rs"));
    assert!(oob
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("out of range")));
}

#[tokio::test]
async fn pdf_page_fragment_uses_exact_page_starts_and_never_fuzzy_matches_page_40() {
    // 40-page PDF where Page 4 (index 3) is scanned/empty and Page 40 (index 39) has text.
    let mut pages: Vec<String> = (1..=40)
        .map(|p| {
            if p == 4 {
                String::new()
            } else {
                format!("PDF content marker for page {p} with enough prose to distinguish it.")
            }
        })
        .collect();
    pages[39] = "Page forty unique marker text.".to_string();
    let page_refs: Vec<&str> = pages.iter().map(String::as_str).collect();
    let pdf_bytes = build_minimal_text_pdf(&page_refs);
    let worker = Some(Path::new(env!("CARGO_BIN_EXE_pleb")));

    // 1. `#page=2` resolves cleanly via exact `page_starts`.
    let p2 = extract_pdf_supervised(
        &pdf_bytes,
        &ExtractOptions {
            max_bytes: Some(300),
            fragment: Some(FragmentTarget::PdfPage(2)),
            ..Default::default()
        },
        worker,
    )
    .await
    .unwrap()
    .document;
    assert_eq!(p2.fragment_matched.as_deref(), Some("page=2"));
    assert!(p2.truncated);
    assert!(
        p2.content.starts_with("## Page 2\n"),
        "expected exact jump to Page 2: {}",
        p2.content
    );
    assert!(p2.next_offset.is_some());

    // 2. `#page=4` (scanned/empty) MUST NOT fuzzy-match `## Page 40`!
    let p4 = extract_pdf_supervised(
        &pdf_bytes,
        &ExtractOptions {
            max_bytes: Some(300),
            fragment: Some(FragmentTarget::PdfPage(4)),
            ..Default::default()
        },
        worker,
    )
    .await
    .unwrap()
    .document;
    assert_eq!(p4.fragment_matched, None);
    assert!(
        !p4.content.contains("Page 40") && !p4.content.contains("Page forty"),
        "scanned Page 4 must never fuzzy-match Page 40: {}",
        p4.content
    );
    assert!(
        p4.warning
            .as_deref()
            .is_some_and(|w| w.contains("no extractable text")),
        "expected scanned/blank page warning: {:?}",
        p4.warning
    );

    // 3. `#page=99` reports out-of-range warning.
    let p99 = extract_pdf_supervised(
        &pdf_bytes,
        &ExtractOptions {
            max_bytes: Some(300),
            fragment: Some(FragmentTarget::PdfPage(99)),
            ..Default::default()
        },
        worker,
    )
    .await
    .unwrap()
    .document;
    assert_eq!(p99.fragment_matched, None);
    assert!(
        p99.warning
            .as_deref()
            .is_some_and(|w| w.contains("out of range (document has 40 pages)")),
        "expected out-of-range PDF page warning: {:?}",
        p99.warning
    );
}

#[tokio::test]
async fn loopback_fetch_redacts_secret_fragments_and_evidence_ignores_fragments() {
    let html = html_page_fixture();
    let html_clone = html.clone();
    let srv = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/robots.txt" => MockHttpResponse::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/manual" => MockHttpResponse::build(
            "200 OK",
            "text/html; charset=utf-8",
            &[("Cache-Control", "public, max-age=60")],
            html_clone.as_bytes(),
        ),
        _ => MockHttpResponse::not_found(),
    })
    .await;
    let dir = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_mcp_batch_for_tests: true,
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();

    // 1. Secret-bearing fragment (`#access_token=...` and `#ghp_...`) NEVER echoes in warning.
    for secret in [
        "access_token=topsecret_oauth_value_12345",
        "ghp_1234567890abcdef1234567890abcdef1234",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456ghi",
    ] {
        let out = fetch_document(
            &ctx,
            &format!("{}#{secret}", srv.url("/manual")),
            &FetchOptions {
                extract: ExtractOptions {
                    max_bytes: Some(400),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(out.fragment_matched, None);
        assert_eq!(
            out.warning.as_deref(),
            Some("Requested URL fragment not found; returning document from start.")
        );
        assert!(
            !out.warning.as_deref().unwrap_or("").contains(secret),
            "warning must never echo raw secret fragment"
        );
    }

    // 2. Canonical evidence capture & offline projection reject/ignore fragments.
    let req = PublicFetchRequest::new(
        &ctx,
        &format!("{}#errors", srv.url("/manual")),
        FetchOptions {
            public_only: false,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let repr = acquire_public_representation_for_evidence(&ctx, &req)
        .await
        .unwrap();
    let canonical = CanonicalExtractOptions::canonical().to_extract_options();
    assert!(canonical.fragment.is_none());
    let projected = project_representation_offline(
        None,
        &repr.raw_bytes,
        &repr.recipe,
        repr.content_type.as_deref(),
        &canonical,
    )
    .await
    .unwrap();
    assert_eq!(projected.document.fragment_matched, None);
    assert!(projected.document.content.starts_with("# Reference Manual"));

    // Non-canonical options carrying a fragment must be refused by offline canonical projection.
    let bad_opts = ExtractOptions {
        fragment: Some(FragmentTarget::Anchor("errors".into())),
        ..canonical
    };
    assert!(project_representation_offline(
        None,
        &repr.raw_bytes,
        &repr.recipe,
        repr.content_type.as_deref(),
        &bad_opts,
    )
    .await
    .is_err());
}

#[tokio::test]
async fn search_read_groups_multi_anchor_hits_into_one_http_request_and_preserves_scoped_literal() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let html = html_page_fixture();
    let srv = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/manual" => {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            MockHttpResponse::ok("text/html; charset=utf-8", html.as_bytes())
        }
        _ => MockHttpResponse::not_found(),
    })
    .await;
    let dir = TempStateDir::new();
    let ctx = Arc::new(
        RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_mcp_batch_for_tests: true,
            ..Default::default()
        })
        .unwrap(),
    );

    let base = srv.url("/manual");
    let search_hits = vec![
        SearchResult {
            title: "Errors".into(),
            url: format!("{base}#errors"),
            snippet: "Error handling".into(),
            published_date: None,
            extra_snippets: Vec::new(),
            alternate_urls: Vec::new(),
            is_image: false,
            note: None,
        },
        SearchResult {
            title: "Configuration".into(),
            url: format!("{base}#configuration"),
            snippet: "Configuration".into(),
            published_date: None,
            extra_snippets: Vec::new(),
            alternate_urls: Vec::new(),
            is_image: false,
            note: None,
        },
        SearchResult {
            title: "Missing Anchor Fallback".into(),
            url: format!("{base}#nonexistent-anchor"),
            snippet: "Fallback".into(),
            published_date: None,
            extra_snippets: Vec::new(),
            alternate_urls: Vec::new(),
            is_image: false,
            note: None,
        },
    ];
    let plan = SearchReadPlan {
        max_bytes: 500,
        focus: None,
        outline: false,
        no_links: false,
    };
    let prepared = prepare_search_read_requests(
        &ctx,
        &search_hits,
        "serialization json.dumps",
        vec![format!("127.0.0.1:{}", srv.port())],
        &plan,
    )
    .unwrap();
    // Scoped search reads keep `no_cache: true` and `SourceMode::Literal`.
    assert_eq!(prepared.requests.len(), 3);
    for req in &prepared.requests {
        assert!(req.options().no_cache);
        assert_eq!(req.options().source, SourceMode::Literal);
    }

    let items = execute_search_read_requests(Arc::clone(&ctx), prepared).await;
    assert_eq!(items.len(), 3);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "three multi-anchor hits on one page must issue exactly 1 HTTP request"
    );

    let BatchItemResult::Success(first) = &items[0] else {
        panic!("expected success for #errors: {:?}", items[0]);
    };
    assert_eq!(first.url, format!("{base}#errors"));
    assert_eq!(first.fragment_matched.as_deref(), Some("errors"));
    assert!(first
        .content
        .as_deref()
        .unwrap()
        .starts_with("## Error Handling"));

    let BatchItemResult::Success(second) = &items[1] else {
        panic!("expected success for #configuration: {:?}", items[1]);
    };
    assert_eq!(second.url, format!("{base}#configuration"));
    assert_eq!(second.fragment_matched.as_deref(), Some("configuration"));
    assert!(second
        .content
        .as_deref()
        .unwrap()
        .starts_with("## Configuration"));

    let BatchItemResult::Success(third) = &items[2] else {
        panic!(
            "expected success for #nonexistent-anchor fallback: {:?}",
            items[2]
        );
    };
    assert_eq!(third.url, format!("{base}#nonexistent-anchor"));
    assert_eq!(third.fragment_matched, None);
    assert!(
        third
            .content
            .as_deref()
            .unwrap()
            .contains("json.dumps"),
        "missing anchor in search-read must fall back to derived query focus without extra fetch: {:?}",
        third.content
    );
}

/// Hits that share a page must read like separate fetches of their URLs, whatever
/// representation the origin serves.
#[tokio::test]
async fn grouped_search_reads_match_separate_fetches_of_every_representation() {
    let prose = "Calibrated relays keep their rating after the coil has cooled. ".repeat(40);
    let markdown = format!(
        "{prose}\n\n## Errors\n\nRetry the relay once.\n\n{prose}\n\n## Limits\n\n185 mA.\n"
    );
    let page = html_page_fixture();
    let linked = format!(
        r#"<title>Relay guide</title><meta name="author" content="Bench Team"><meta property="article:published_time" content="2026-08-01"><link rel="alternate" type="text/markdown" href="/relay.md"><main><p>{prose}</p></main>"#
    );
    let legacy = [
        b"<meta charset=windows-1252><title>Caf\xe9</title><main><h1>Caf\xe9</h1><p>".as_slice(),
        prose.as_bytes(),
        b"</p><h2 id=errors>Erreurs</h2><p>D\xe9j\xe0 vu.</p><h2 id=limits>Limites</h2><p>185 mA.</p></main>",
    ]
    .concat();
    let srv = MockHttpServer::spawn(move |req| match req.path.as_str() {
        "/manual" => MockHttpResponse::ok("text/html; charset=utf-8", page.as_bytes()),
        "/linked" => MockHttpResponse::ok("text/html; charset=utf-8", linked.as_bytes()),
        "/relay.md" | "/notes" => {
            MockHttpResponse::ok("text/markdown; charset=utf-8", markdown.as_bytes())
        }
        "/legacy" => MockHttpResponse::ok("text/html", &legacy),
        "/moved" => MockHttpResponse::redirect("302 Found", "/manual"),
        "/moved-to-limits" => MockHttpResponse::redirect("302 Found", "/manual#limits"),
        "/relays.json" => MockHttpResponse::ok(
            "application/json",
            br#"[{"relay":"errors","mA":185},{"relay":"limits","mA":90}]"#,
        ),
        _ => MockHttpResponse::not_found(),
    })
    .await;
    // Nothing that one read leaves behind may help the other.
    let fresh = || {
        let dir = TempStateDir::new();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_mcp_batch_for_tests: true,
            ..Default::default()
        })
        .unwrap();
        (dir, Arc::new(ctx))
    };
    let row = |item: &BatchItemResult| {
        let mut row = serde_json::to_value(item).unwrap();
        row.as_object_mut().unwrap().remove("timing_ms").unwrap();
        row
    };
    let plan = SearchReadPlan {
        max_bytes: 600,
        focus: None,
        outline: false,
        no_links: false,
    };
    let mut differences = Vec::new();
    for (path, strategy, title) in [
        ("/manual", "cronet", Some("Reference Manual")),
        ("/linked", "markdown_mirror", Some("Relay guide")),
        ("/notes", "cronet", None),
        ("/legacy", "cronet", Some("Café")),
        ("/relays.json", "cronet", None),
        ("/moved", "cronet", Some("Reference Manual")),
        ("/moved-to-limits", "cronet", Some("Reference Manual")),
    ] {
        let orders = [
            ["#errors", "#limits", "#configuration"],
            ["", "#概要", "#errors"],
        ];
        for anchors in orders {
            let hits: Vec<_> = anchors
                .iter()
                .map(|anchor| SearchResult {
                    title: String::new(),
                    url: format!("{}{anchor}", srv.url(path)),
                    snippet: String::new(),
                    published_date: None,
                    extra_snippets: Vec::new(),
                    alternate_urls: Vec::new(),
                    is_image: false,
                    note: None,
                })
                .collect();
            let (_state, ctx) = fresh();
            // No usable query words, so a missing anchor keeps its own reply.
            let prepared =
                prepare_search_read_requests(&ctx, &hits, "", Vec::new(), &plan).unwrap();
            assert!(prepared.fallback_focuses.iter().all(Option::is_none));
            let requests: Vec<_> = prepared
                .requests
                .iter()
                .map(|request| (request.url().to_owned(), request.options().clone()))
                .collect();
            let before = srv.hits_for(path);
            let grouped = execute_search_read_requests(ctx, prepared).await;
            assert_eq!(srv.hits_for(path) - before, 1, "{path}");
            for ((url, options), item) in requests.iter().zip(&grouped) {
                let (_state, ctx) = fresh();
                let single = fetch_document(&ctx, url, options).await;
                let single = BatchItemResult::from_result(url, single, false);
                let (grouped, single) = (row(item), row(&single));
                for key in grouped.as_object().unwrap().keys() {
                    if grouped[key] != single[key] {
                        differences
                            .push(format!("{url} {key}: {} != {}", grouped[key], single[key]));
                    }
                }
                for key in single.as_object().unwrap().keys() {
                    if grouped.get(key).is_none() {
                        differences.push(format!("{url} {key}: missing, not {}", single[key]));
                    }
                }
                assert_eq!(single["strategy"], strategy, "{path}");
                assert_eq!(single["title"].as_str(), title, "{path}");
            }
        }
    }
    assert!(differences.is_empty(), "{differences:#?}");
}
