use super::cache::*;
use super::escalation::*;
use super::source::{raw_representation, RawRepresentationData};
use super::*;
use crate::fetch::representation::raw_forge_draft;
use crate::fetch::{sha256_hex, FetchOptions};

#[tokio::test]
async fn vary_accept_replays_only_the_requested_anonymous_variant() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        use_daemon: false,
        cdp_url: Some("ws://127.0.0.1:1/devtools/browser/unreachable".into()),
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    for (n, vary) in ["accept", "accept, accept-encoding"].iter().enumerate() {
        let url = url::Url::parse(&format!("https://example.org/docs/{n}")).unwrap();
        for (accept, mime, strategy, body) in [
            (
                AcceptClass::Html,
                "text/html",
                "cronet",
                "<main><p>HTML variant</p></main>",
            ),
            (
                AcceptClass::MarkdownNegotiate,
                "text/markdown",
                "markdown_negotiated",
                "# Markdown variant",
            ),
        ] {
            let key = PageCacheKey::build(&url, accept).key_hex();
            let evidence = HttpCacheEvidence {
                cache_evidence_complete: true,
                anonymous_cache_request: true,
                markdown_discovery_checked: true,
                vary: vec![vary.to_string()],
                cache_control: vec!["public, max-age=300".into()],
                ..Default::default()
            };
            assert!(ctx
                .page_cache
                .store(
                    ctx.page_cache.current_generation().unwrap(),
                    None,
                    &key,
                    &crate::policy::PageCacheStoreInput {
                        request_url: url.to_string(),
                        final_url: url.to_string(),
                        extract_base_url: None,
                        navigational_links: None,
                        status_code: 200,
                        content_type: Some(mime.into()),
                        strategy: strategy.into(),
                        content_outcome: ContentOutcome::Complete,
                        body: body.as_bytes(),
                    },
                    &evidence,
                    now_unix_secs()
                )
                .unwrap());
            let crate::policy::PageCacheLookup::Fresh(entry) =
                ctx.page_cache.lookup(&key, now_unix_secs())
            else {
                panic!()
            };
            assert!(!entry.replay_allowed(true, false));
        }
        let site = SiteCache::key(&url);
        ctx.site_cache.record(&site, "cdp");
        assert_eq!(ctx.site_cache.get(&site).unwrap().strategy, "cdp");
        assert!(ctx.cdp_renderer().is_some());
        for (source, expected) in [
            (SourceMode::Negotiate, "Markdown variant"),
            (SourceMode::Auto, "HTML variant"),
        ] {
            let output = crate::fetch::fetch_document(
                &ctx,
                url.as_str(),
                &FetchOptions {
                    source,
                    respect_robots: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(
                output.cached && output.content.contains(expected),
                "{}",
                output.content
            );
        }
    }
}

#[tokio::test]
async fn auto_reveal_uses_static_html_and_checks_only_requested_gates() {
    use crate::extract::{ExtractOptions, RevealPolicy};
    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        use_daemon: false,
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let url = url::Url::parse("https://example.org/controls").unwrap();
    let body = r#"<main><h1>Quickstart</h1><div role="tablist"><button role="tab" aria-selected="true" aria-controls="one">First</button><button role="tab" aria-selected="false" aria-controls="two">Second</button></div><div role="tabpanel" id="one">Visible instructions</div><div role="tabpanel" hidden id="two">Hidden instructions</div><button aria-expanded="false" aria-controls="remote">Other details</button></main>"#;
    let parsed = ParsedHtml::parse(body);
    let mut extract = ExtractOptions {
        reveal: RevealPolicy::Tabs,
        ..Default::default()
    };
    assert!(parsed.satisfies_reveal(&extract));
    extract.reveal = RevealPolicy::All;
    assert!(!parsed.satisfies_reveal(&extract));
    let mounted = body.replace(
        "</main>",
        "<div id=remote hidden>Detailed instructions</div></main>",
    );
    assert!(ParsedHtml::parse(&mounted).satisfies_reveal(&extract));
    for incomplete in [
        mounted.replace("</div><div role=\"tabpanel\" id=\"one\">", "<button role=tab aria-label=Third aria-selected=false aria-controls=missing></button></div><div role=\"tabpanel\" id=\"one\">"),
        body.replace("Other details", "EU"),
        mounted.replace("id=remote hidden", "id=remote hidden class=newsletter"),
    ] {
        assert!(!ParsedHtml::parse(&incomplete).satisfies_reveal(&extract), "{incomplete}");
    }
    extract.reveal = RevealPolicy::Disclosures;
    assert!(ParsedHtml::parse(&mounted).satisfies_reveal(&extract));
    assert!(!parsed.satisfies_reveal(&extract));
    extract.reveal = RevealPolicy::Tabs;
    assert!(
        !ParsedHtml::parse("<main><button role=tab>Load dynamically</button></main>")
            .satisfies_reveal(&extract)
    );
    let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
    let ev = HttpCacheEvidence {
        cache_evidence_complete: true,
        anonymous_cache_request: true,
        cache_control: vec!["public, max-age=300".into()],
        ..Default::default()
    };
    assert!(ctx
        .page_cache
        .store(
            ctx.page_cache.current_generation().unwrap(),
            None,
            &key,
            &crate::policy::PageCacheStoreInput {
                request_url: url.to_string(),
                final_url: url.to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "cronet".into(),
                content_outcome: ContentOutcome::Complete,
                body: body.as_bytes()
            },
            &ev,
            now_unix_secs()
        )
        .unwrap());
    let output = crate::fetch::fetch_document(
        &ctx,
        url.as_str(),
        &FetchOptions {
            extract,
            respect_robots: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        output.cached && !output.escalated && output.content.contains("Hidden instructions"),
        "{}",
        output.content
    );
    assert_eq!(output.strategy, "cronet");
}

#[tokio::test]
async fn cached_markdown_inherits_only_missing_html_metadata() {
    for mime in ["text/markdown", "text/plain"] {
        check_cached_markdown(mime).await;
    }
}

async fn check_cached_markdown(mime: &str) {
    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        use_daemon: false,
        no_web_bot_auth: true,
        ..Default::default()
    })
    .unwrap();
    let url = url::Url::parse("https://example.org/pricing").unwrap();
    let key = PageCacheKey::build(&url, AcceptClass::MarkdownNegotiate).key_hex();
    let body = b"---\nauthor: Markdown Editor\n---\n\nPlan comparison.\n<script type='application/ld+json'>{\"name\":\"Hidden\"}</script>";
    let evidence = HttpCacheEvidence {
        cache_evidence_complete: true,
        anonymous_cache_request: true,
        cache_control: vec!["public, max-age=300".into()],
        vary: vec!["Accept".into()],
        ..Default::default()
    };
    let digest = sha256_hex(body);
    let mirror_metadata = crate::policy::page_cache::MirrorMetadata {
        title: Some("HTML plans".into()),
        author: Some("HTML Editor".into()),
        published_date: Some("2026-08-01".into()),
        is_paid_content: false,
    };
    ctx.page_cache
        .commit_or_evict_async(crate::policy::page_cache::CacheCommit {
            observation: crate::policy::page_cache::CacheObservation::new(
                ctx.page_cache.current_generation().unwrap(),
                key,
                None,
            ),
            disposition: crate::policy::page_cache::CacheWriteDisposition::Commit {
                input: &crate::policy::PageCacheStoreInput {
                    request_url: url.to_string(),
                    final_url: url.to_string(),
                    extract_base_url: None,
                    navigational_links: Some(vec![crate::policy::page_cache::CachedLink(
                        "https://example.org/html-only".into(),
                        None,
                        extract::dom::LinkPriority::Normal,
                    )]),
                    status_code: 200,
                    content_type: Some(mime.into()),
                    strategy: "markdown_negotiated".into(),
                    content_outcome: ContentOutcome::Complete,
                    body,
                },
                evidence: &evidence,
                now_unix: now_unix_secs(),
                body_sha256: &digest,
                mirror_metadata: Some(&mirror_metadata),
            },
        })
        .await;
    let fetched = crate::fetch::fetch_document_with_links(
        &ctx,
        url.as_str(),
        &FetchOptions {
            source: SourceMode::Negotiate,
            render: RenderMode::Cronet,
            respect_robots: false,
            ..Default::default()
        },
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        fetched.discovered_links_with_titles[0].0.path(),
        "/html-only"
    );
    let output = fetched.output;
    assert!(!output.content.contains("Hidden"));
    assert!(output.cached);
    assert_eq!(output.title.as_deref(), Some("HTML plans"));
    assert_eq!(output.author.as_deref(), Some("Markdown Editor"));
    assert_eq!(output.published_date.as_deref(), Some("2026-08-01"));
}

#[test]
fn markdown_cache_requires_fresh_discovery_metadata() {
    let md = HttpCacheEvidence {
        cache_evidence_complete: true,
        anonymous_cache_request: true,
        cache_control: vec!["max-age=300".into()],
        ..Default::default()
    };
    assert!(html_covers_markdown(&md, &md, 123));
    for control in ["no-cache", "max-age=0", "max-age=10"] {
        let html = HttpCacheEvidence {
            cache_control: vec![control.into()],
            etag: Some("html".into()),
            ..md.clone()
        };
        assert!(!html_covers_markdown(&html, &md, 123));
    }
}

#[test]
fn learned_cef_yields_to_auto_discovery_on_literal_hits_and_cache_bypass() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let url = url::Url::parse("https://example.org/plans").unwrap();
    let site = SiteCache::key(&url);
    ctx.site_cache.record(&site, "cef");
    let hint = ctx.site_cache.get(&site).unwrap();
    let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
    let html = br#"<link rel="alternate" type="text/markdown" href="/plans.md"><main>Plans</main>"#;
    let now = now_unix_secs();
    assert!(ctx
        .page_cache
        .store(
            ctx.page_cache.current_generation().unwrap(),
            None,
            &key,
            &crate::policy::PageCacheStoreInput {
                request_url: url.to_string(),
                final_url: url.to_string(),
                extract_base_url: None,
                navigational_links: None,
                status_code: 200,
                content_type: Some("text/html".into()),
                strategy: "cronet".into(),
                content_outcome: ContentOutcome::Complete,
                body: html
            },
            &HttpCacheEvidence {
                anonymous_cache_request: true,
                cache_evidence_complete: true,
                cache_control: vec!["public, max-age=60".into()],
                ..Default::default()
            },
            now
        )
        .unwrap());
    let hit = ctx.page_cache.lookup(&key, now);
    assert!(matches!(hit, crate::policy::PageCacheLookup::Fresh(_)));
    assert!(!hint.applies_to_source(SourceMode::Auto, false, false, Some(&hit), &key));
    assert!(!hint.applies_to_source(SourceMode::Auto, false, true, None, &key));
    assert!(hint.applies_to_source(SourceMode::Literal, false, false, Some(&hit), &key));
    for lookup in [None, Some(&crate::policy::PageCacheLookup::Miss)] {
        assert!(!hint.applies_to_source(SourceMode::Auto, false, false, lookup, &key));
    }
    ctx.site_cache.record_cef(&site, Some(&key));
    let required = ctx.site_cache.get(&site).unwrap();
    assert!(required.applies_to_source(SourceMode::Auto, false, false, None, &key));
    assert!(!required.applies_to_source(SourceMode::Auto, false, false, None, "other"));
    assert!(!required.applies_to_source(SourceMode::Auto, false, true, None, &key));
    assert!(!required.applies_to_source(SourceMode::Auto, false, false, Some(&hit), &key));
}

#[test]
fn self_advertisement_requires_an_explicit_negotiation_probe() {
    let url = url::Url::parse("https://example.org/pricing").unwrap();
    let doc = ParsedHtml::parse(
        r#"<link rel="alternate" type="text/markdown" href="/pricing#markdown">"#,
    );
    assert_eq!(doc.markdown_advertisement(&url, true), Some(url.clone()));
    assert!(doc.markdown_advertisement(&url, false).is_none());
}

#[tokio::test]
async fn cdp_learns_only_from_organic_escalation() {
    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let url = "https://example.org/docs/page";
    let key = SiteCache::key(&url::Url::parse(url).unwrap());
    for escalated in [false, true] {
        classify_rendered_result(
            &ctx,
            RenderedClassification {
                site_key: Some(&key),
                requested_url: url,
                strategy: "cdp",
                final_url: url.into(),
                status_code: 200,
                html: "<main><h1>Guide</h1><p>This page has finished rendering with useful content.</p></main>".into(),
                content_type: Some("text/html".into()),
                capture_meta: Default::default(),
                escalated,
            },
        ).await
        .unwrap();
        let sibling = SiteCache::key(&url::Url::parse("https://example.org/docs/next").unwrap());
        assert_eq!(
            ctx.site_cache.get(&sibling).map(|e| e.strategy).as_deref(),
            escalated.then_some("cdp")
        );
    }
}

#[tokio::test]
async fn rendered_landmarks_distinguish_hydrated_pages_from_js_shells() {
    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let url = "https://example.org/app";
    let key = SiteCache::key(&url::Url::parse(url).unwrap());
    let classify = async |html: &str| {
        classify_rendered_result(
            &ctx,
            RenderedClassification {
                site_key: Some(&key),
                requested_url: url,
                strategy: "cef",
                final_url: url.into(),
                status_code: 200,
                html: html.into(),
                content_type: Some("text/html".into()),
                capture_meta: Default::default(),
                escalated: true,
            },
        )
        .await
        .unwrap()
        .content_outcome
    };
    let soft_404 = concat!(
        "<noscript>It is necessary to enable JavaScript</noscript>",
        "<main><h1>Crate not found</h1><p>This crate does not exist on crates.io.</p></main>",
    );
    assert_eq!(classify(soft_404).await, ContentOutcome::Complete);
    assert_eq!(ctx.site_cache.get(&key).unwrap().strategy, "cef");
    for tag in ["noscript", "script", "template"] {
        let html = format!("<main><{tag}>Please enable JavaScript to continue</{tag}><h1>Item not found</h1><p>The requested package is unavailable.</p></main><script></script><script></script><script></script>");
        assert_eq!(classify(&html).await, ContentOutcome::Complete);
    }
    for shell in [
        "<div id='root'></div><noscript>Please enable JavaScript</noscript>",
        "<main>Please enable JavaScript to continue</main>",
        "<main><nav>Search Help Contact About Legal and Privacy</nav></main><noscript>Please enable JavaScript to continue</noscript>",
        "<div hidden><main>The requested package is unavailable.</main></div><noscript>Please enable JavaScript to continue</noscript>",
    ] {
        assert_eq!(classify(shell).await, ContentOutcome::IncompleteShell);
    }
}

#[test]
fn github_blob_data_uses_structured_projection_and_preserves_raw_bytes() {
    let project = |ext: &str, body: &str, options: &extract::ExtractOptions| {
        let url =
            url::Url::parse(&format!("https://github.com/org/repo/blob/main/file.{ext}")).unwrap();
        let candidate = crate::policy::resolve_raw_source_candidate(&url).unwrap();
        let raw = raw_representation(
            url.as_str(),
            &url,
            &candidate,
            RawRepresentationData {
                raw_bytes: body.as_bytes().to_vec(),
                raw_url: candidate.raw_url.to_string(),
                status_code: 200,
                content_type: Some("text/plain; charset=utf-8".into()),
                acquired_sha256: sha256_hex(body.as_bytes()),
                cache_evidence: Default::default(),
                cached: false,
                revalidated: false,
            },
        );
        assert_eq!(raw.raw_bytes, body.as_bytes());
        raw_forge_draft(
            &raw.raw_bytes,
            &raw.recipe,
            raw.content_type.as_deref(),
            options,
        )
        .unwrap()
        .finalize(options, false)
    };
    let clean = extract::ExtractOptions::default();
    let csv = "id,name\n1,alpha\n";
    for (ext, body) in [
        ("csv", csv),
        ("TSV", "id\tname\n1\talpha\n"),
        ("json", r#"[{"id":1,"name":"alpha"}]"#),
        ("ndjson", r#"{"id":1,"name":"alpha"}"#),
        ("jsonl", r#"{"id":1,"name":"alpha"}"#),
    ] {
        let doc = project(ext, body, &clean);
        assert!(doc.content.contains("## Summary"), "{}", doc.content);
        assert!(doc.content.contains("alpha"));
        if ext.eq_ignore_ascii_case("csv") || ext.eq_ignore_ascii_case("tsv") {
            assert!(doc.content.contains("## Table"));
        }
    }
    let broken = project("json", "malformed JSON input", &clean);
    assert!(broken.warning.unwrap().contains("malformed JSON"));
    assert!(broken.content.contains("malformed JSON input"));
    let full = extract::ExtractOptions {
        scope: extract::ExtractionScope::Full,
        ..Default::default()
    };
    for (ext, body) in [
        ("csv", csv),
        ("json", "{ \"id\": 42 }\r\n"),
        ("json", "{broken"),
    ] {
        assert_eq!(project(ext, body, &full).content, body);
    }
    for (ext, lang) in [
        ("rs", "rust"),
        ("py", "python"),
        ("toml", "toml"),
        ("yaml", "yaml"),
        ("jsonc", "json"),
    ] {
        assert!(project(ext, "example", &clean)
            .content
            .contains(&format!("```{lang}")));
    }
    assert_eq!(project("md", "# Title", &clean).content.trim(), "# Title");
}

#[test]
fn aws_waf_status_pairs_are_terminal_in_ordinary_and_public_acquisition() {
    use crate::classify::classify_definitive_challenge_headers;
    use crate::transport::{ChallengeTransportError, DiagnosticHeaders};

    for (status, action) in [
        (202, "challenge"),
        (405, "CaPtChA"),
        (403, "captcha"),
        (503, "challenge"),
    ] {
        let mut headers = DiagnosticHeaders::default();
        headers.capture_header("x-amzn-waf-action", action);
        let reason = classify_definitive_challenge_headers(status, &headers).unwrap();
        let error: anyhow::Error = ChallengeTransportError {
            url: "https://example.com/README.md".into(),
            status,
            block_reason: reason.block_reason(),
            reason: reason.to_string(),
        }
        .into();
        assert!(is_terminal_acquisition_error(&error, false));
        assert!(is_terminal_acquisition_error(&error, true));
        assert!(
            matches!(map_acquisition_error("https://example.com", error, 1),
            FetchError::Challenge { status: mapped, .. } if mapped == status)
        );
    }
    for (status, action) in [
        (200, "challenge"),
        (202, "captcha"),
        (405, "challenge"),
        (403, "notcaptcha"),
    ] {
        let mut headers = DiagnosticHeaders::default();
        headers.capture_header("x-amzn-waf-action", action);
        assert!(classify_definitive_challenge_headers(status, &headers).is_none());
    }
}

#[test]
fn raw_and_mirror_probes_preserve_confirmed_challenges_in_both_modes() {
    let mut response = crate::transport::HttpResponse {
        status: 503,
        final_url: "https://example.com/README.md".into(),
        content_type: Some("text/markdown".into()),
        link_header: None,
        location_header: None,
        set_cookies: Vec::new(),
        diagnostics: Default::default(),
        cache_evidence: Default::default(),
        body: b"<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing... /cdn-cgi/challenge-platform/</body></html>".to_vec(),
    };
    for evidence_capture in [false, true] {
        let error = probe_is_binary_or_html(&response, evidence_capture).unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(matches!(
            error,
            FetchError::Challenge { status: 503, url, .. } if url == response.final_url
        ));
    }

    response.status = 202;
    response.body.clear();
    response
        .diagnostics
        .capture_header("x-amzn-waf-action", "challenge");
    for evidence_capture in [false, true] {
        let error = probe_is_binary_or_html(&response, evidence_capture).unwrap_err();
        assert_eq!(error.exit_code(), 2);
        assert!(matches!(error, FetchError::Challenge { status: 202, .. }));
    }
}

#[test]
fn raw_and_mirror_probes_admit_declared_bomless_utf16_markdown() {
    let markdown = "# Features\n\n- Fast\n- Local\n";
    for (charset, encode) in [
        ("utf-16le", u16::to_le_bytes as fn(u16) -> [u8; 2]),
        ("utf-16be", u16::to_be_bytes),
    ] {
        let mut response = crate::transport::HttpResponse {
            status: 200,
            final_url: "https://example.com/README.md".into(),
            content_type: Some(format!("text/markdown; charset={charset}")),
            link_header: None,
            location_header: None,
            set_cookies: Vec::new(),
            diagnostics: Default::default(),
            cache_evidence: Default::default(),
            body: markdown.encode_utf16().flat_map(encode).collect(),
        };
        assert_eq!(response.text(), markdown);
        for evidence_capture in [false, true] {
            assert!(!probe_is_binary_or_html(&response, evidence_capture).unwrap());
        }
        response.content_type = Some("text/markdown".into());
        assert!(probe_is_binary_or_html(&response, true).unwrap());
        response.body = b"<!DOCTYPE html><html><body>Pricing</body></html>".to_vec();
        assert!(probe_is_binary_or_html(&response, true).unwrap());
    }
}

#[test]
fn capture_reconstructs_unsigned_cookieless_headers_without_validators() {
    let live = RequestHeaderOptions {
        accept_markdown: true,
        public_only: true,
        pdf_max_body_bytes: Some(100),
        referer: Some("https://example.com/session".into()),
        if_none_match: Some("\"warm-cache\"".into()),
        if_modified_since: Some("Wed, 01 Jan 2020 00:00:00 GMT".into()),
        web_bot_auth: Some(crate::transport::WebBotAuthHeaders {
            signature_agent: "agent".into(),
            signature_input: "input".into(),
            signature: "signature".into(),
        }),
        ..Default::default()
    };
    let capture = capture_request_headers(&live);
    assert!(capture.stateless_anonymous);
    assert!(capture.public_only);
    assert!(capture.disable_redirects);
    assert!(capture.accept_markdown);
    assert_eq!(capture.pdf_max_body_bytes, Some(100));
    assert!(capture.web_bot_auth.is_none());
    assert!(capture.referer.is_none());
    assert!(capture.if_none_match.is_none());
    assert!(capture.if_modified_since.is_none());
}

#[tokio::test]
async fn w1b_fetch_attempt_trace_parity_across_cache_network_and_explicit_render_modes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    std::env::set_var("PLEB_NO_KEYCHAIN", "1");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if sock.read(&mut buf).await.unwrap_or(0) == 0 {
                    return;
                }
                let body = "<html><head><title>Trace Page</title></head><body><main><p>Trace parity body text.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = crate::evidence::tests::StateDirectory::new();
    let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
        state_dir: state.path().to_owned(),
        use_daemon: false,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        ..Default::default()
    })
    .unwrap();
    let parsed = url::Url::parse(&format!("http://{addr}/trace")).unwrap();
    let make_req = |render_mode| AcquireRequest {
        override_client: None,
        parsed: &parsed,
        render_mode,
        source_mode: SourceMode::Auto,
        wait_for_selector: None,
        respect_robots: false,
        reveal: crate::extract::RevealPolicy::None,
        scroll_steps: 0,
        no_cache: false,
        public_only: false,
        authorized_origin: None,
        collect_links: false,
        expected_sha256: None,
        mode: AcquisitionMode::Standard,
        disable_structured_api: false,
        save_unsupported: false,
    };

    // 1. Cold network fetch records primary transport strategy without escalation.
    let mut cold_trace = crate::fetch::FetchAttemptTrace::default();
    let cold_page = acquire_page(&ctx, make_req(RenderMode::Cronet), Some(&mut cold_trace))
        .await
        .unwrap();
    assert!(!cold_page.cached);
    assert_eq!(
        cold_trace.strategy.as_deref(),
        Some(cold_page.strategy.as_str())
    );
    assert!(!cold_trace.escalated);

    // 2. Warm fresh cache hit preserves empty trace (never touched network or renderer).
    let mut warm_trace = crate::fetch::FetchAttemptTrace::default();
    let warm_page = acquire_page(&ctx, make_req(RenderMode::Auto), Some(&mut warm_trace))
        .await
        .unwrap();
    assert!(warm_page.cached);
    assert_eq!(warm_trace.strategy, None);
    assert!(!warm_trace.escalated);

    // 3. Explicit unavailable render=cef / render=cdp stamp the requested strategy.
    let mut cef_trace = crate::fetch::FetchAttemptTrace::default();
    let Err(cef_err) = acquire_page(&ctx, make_req(RenderMode::Cef), Some(&mut cef_trace)).await
    else {
        panic!("expected CefUnavailable");
    };
    assert!(matches!(cef_err, FetchError::CefUnavailable(_)));
    assert_eq!(cef_trace.strategy.as_deref(), Some("cef"));
    assert!(!cef_trace.escalated);

    let mut cdp_trace = crate::fetch::FetchAttemptTrace::default();
    let Err(cdp_err) = acquire_page(&ctx, make_req(RenderMode::Cdp), Some(&mut cdp_trace)).await
    else {
        panic!("expected CdpUnavailable");
    };
    assert!(matches!(cdp_err, FetchError::CdpUnavailable(_)));
    assert_eq!(cdp_trace.strategy.as_deref(), Some("cdp"));
    assert!(!cdp_trace.escalated);

    server.abort();
}
