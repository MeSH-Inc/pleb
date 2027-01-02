use super::acquire::is_non_retryable_cef_error;
use super::*;
use crate::context::{ensure_private_dir, RuntimeConfig};
use crate::extract::{ResourceDescriptor, ResourceSalience};
use crate::policy::{RawSourceCandidate, RawSourceKind};
use crate::transport::TransportError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TestEnv {
    dir: std::path::PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(8000);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        Self { dir }
    }

    fn path(&self) -> &std::path::Path {
        &self.dir
    }

    fn ctx(&self) -> RuntimeContext {
        self.ctx_with(|_| {})
    }

    fn ctx_with(&self, configure: impl FnOnce(&mut RuntimeConfig)) -> RuntimeContext {
        let mut cfg = RuntimeConfig {
            state_dir: self.dir.clone(),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        };
        configure(&mut cfg);
        RuntimeContext::new(cfg).unwrap()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct HttpReply {
    status: &'static str,
    extra_headers: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpReply {
    fn ok(content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self::status("200 OK", content_type, body)
    }

    fn status(status: &'static str, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            extra_headers: "",
            content_type,
            body: body.into(),
        }
    }

    fn with_headers(mut self, extra_headers: &'static str) -> Self {
        self.extra_headers = extra_headers;
        self
    }

    fn redirect(location: &'static str) -> Self {
        Self {
            status: "302 Found",
            extra_headers: location,
            content_type: "",
            body: Vec::new(),
        }
    }

    fn not_found() -> Self {
        Self::status("404 Not Found", "text/plain", b"not found".as_slice())
    }

    fn encode(self) -> Vec<u8> {
        let ct = if self.content_type.is_empty() {
            String::new()
        } else {
            format!("Content-Type: {}\r\n", self.content_type)
        };
        let hdr = format!(
            "HTTP/1.1 {}\r\n{}{ct}Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            self.extra_headers,
            self.body.len()
        );
        let mut out = hdr.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

struct MockServer {
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_server<F>(handler: F) -> MockServer
where
    F: Fn(&str, &str) -> HttpReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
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
                let _ = sock.write_all(&handler(path, &req).encode()).await;
            });
        }
    });
    MockServer { addr, task }
}

fn res_desc(
    id: &str,
    kind: ResourceKind,
    url: impl Into<String>,
    mime: Option<&str>,
    label: &str,
    salience: ResourceSalience,
) -> ResourceDescriptor {
    ResourceDescriptor {
        identifier: id.into(),
        kind,
        url: url.into(),
        mime_hint: mime.map(str::to_string),
        section_heading: None,
        label: Some(label.into()),
        dimensions: None,
        salience,
        staged_path: None,
        byte_count: None,
        content_type: None,
        acquired_sha256: None,
    }
}

fn fetch_find(resources: ResourcePolicy, query: &str) -> FetchOptions {
    FetchOptions {
        resources,
        extract: ExtractOptions {
            find: Some(query.into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn download_custody_preserves_redirect_hops_and_cookie_usage() {
    let ev = crate::transport::HttpCacheEvidence {
        verified_public_egress: true,
        transport_used_cookies: true,
        redirect_urls: vec![
            "https://example.org/step1".to_string(),
            "https://example.org/step2".to_string(),
        ],
        ..Default::default()
    };
    let custody = custody_from_response_evidence(&ev);
    assert!(custody.verified_public_egress);
    assert!(custody.transport_used_cookies);
    assert_eq!(
        custody.redirect_urls,
        vec!["https://example.org/step1", "https://example.org/step2"]
    );
    assert_eq!(
        custody.acquisition_source,
        crate::history::AcquisitionSource::Network
    );
}

#[test]
fn robots_reports_public_path_but_only_authenticated_origin() {
    let err = FetchError::RobotsDisallowed {
        host: "example.org".into(),
        url: "https://example.org/blocked/doc?lang=en".into(),
    };
    assert_eq!(
        err.to_string(),
        "blocked by robots.txt on example.org: https://example.org/blocked/doc"
    );
    for raw in [
        "https://user:secret@example.org/blocked/doc",
        "https://example.org/blocked/doc?token=hidden",
        "https://example.org/blocked/doc#private",
        "https://example.org/blocked/doc?sig=signed",
    ] {
        assert_eq!(robots_diagnostic(raw), "https://example.org");
    }
    assert!(!sanitize_authenticated_error(err)
        .to_string()
        .contains("/blocked"));
}

#[test]
fn batch_failure_redacts_credentials_in_both_fields() {
    for suffix in ["?access_token=SECRET", "#private", "?token=SECRET#private"] {
        let url = format!("https://example.org/denied/SECRET{suffix}");
        let err = FetchError::RobotsDisallowed {
            host: "example.org".into(),
            url: url.clone(),
        };
        let row = BatchItemResult::from_result(&url, Err(err), false);
        let json = serde_json::to_value(row).unwrap();
        assert_eq!(json["url"], "https://example.org");
        assert_eq!(
            json["error"],
            "blocked by robots.txt on example.org: https://example.org"
        );
    }
}

#[test]
fn static_reveal_only_escalates_network_blocks() {
    for (reason, eligible) in [
        (BlockReason::EdgeWafBlock, true),
        (BlockReason::OriginForbidden, true),
        (BlockReason::CookieWall, false),
        (BlockReason::LoginWall, false),
        (BlockReason::RateLimited, false),
        (BlockReason::BotChallenge, false),
    ] {
        assert_eq!(
            static_reveal_can_escalate(&FetchError::Blocked {
                reason,
                status: 403,
                url: String::new(),
                detail: String::new()
            }),
            eligible
        );
    }
    assert!(!static_reveal_can_escalate(&FetchError::Challenge {
        status: 503,
        url: String::new(),
        block_reason: BlockReason::BotChallenge,
        reason: String::new()
    }));
    assert!(!static_reveal_can_escalate(&FetchError::RobotsDisallowed {
        host: String::new(),
        url: String::new()
    }));
}

#[test]
fn definitive_challenge_transport_error_is_terminal() {
    use crate::classify::classify_definitive_challenge_headers;
    use crate::transport::{ChallengeTransportError, DiagnosticHeaders};

    let mut headers = DiagnosticHeaders::default();
    headers.capture_header("cf-mitigated", "Challenge");
    let reason = classify_definitive_challenge_headers(403, &headers).unwrap();
    assert!(classify_definitive_challenge_headers(200, &headers).is_none());
    let challenged_url = "https://example.org/challenge";
    let error = anyhow::Error::new(ChallengeTransportError {
        url: challenged_url.into(),
        status: 403,
        block_reason: reason.block_reason(),
        reason: reason.to_string(),
    });
    assert_eq!(
        transport_error_kind(&error),
        Some(TransportErrorKind::ChallengeBlocked)
    );
    assert!(!crate::transport::is_retryable_network_error(&error));
    let error = super::acquire::map_transport_error("https://example.org", error, 4096);
    assert_eq!(error.kind(), "challenge");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(error.block_reason(), Some(BlockReason::CloudflareChallenge));
    assert!(matches!(error, FetchError::Challenge { url, .. } if url == challenged_url));
}

#[test]
fn transport_error_kind_maps_directly_to_fetch_error() {
    let timeout = map_transport_error(
        "https://example.com",
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::Timeout,
            "timed out after 5s",
        )),
        1024,
    );
    assert!(matches!(timeout, FetchError::Timeout { .. }));
    assert_eq!(timeout.kind(), "timeout");

    let too_large = map_transport_error(
        "https://example.com",
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::ResponseTooLarge,
            "limit exceeded",
        )),
        2048,
    );
    assert!(matches!(
        too_large,
        FetchError::ResponseTooLarge {
            limit_bytes: 2048,
            ..
        }
    ));

    let http_mismatch = map_transport_error(
        "https://example.com",
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::ProtocolMismatch,
            "daemon protocol v7 incompatible",
        )),
        1024,
    );
    assert!(matches!(http_mismatch, FetchError::Transport(_)));
    assert_eq!(http_mismatch.kind(), "transport");
    assert_eq!(http_mismatch.exit_code(), 1);

    let cef_proto_mismatch = map_transport_error(
        "https://example.com",
        anyhow::Error::new(crate::transport::cef::CefProtocolError(
            "expected v6-meta".into(),
        )),
        1024,
    );
    assert!(matches!(cef_proto_mismatch, FetchError::CefUnavailable(_)));
    assert_eq!(cef_proto_mismatch.kind(), "cef_unavailable");
    assert_eq!(cef_proto_mismatch.exit_code(), 8);

    let cef_daemon_mismatch = super::acquire::map_cef_error(
        "https://example.com",
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::ProtocolMismatch,
            "legacy daemon missing egress-v2",
        )),
    );
    assert!(matches!(cef_daemon_mismatch, FetchError::CefUnavailable(_)));
    assert_eq!(cef_daemon_mismatch.kind(), "cef_unavailable");
    assert_eq!(cef_daemon_mismatch.exit_code(), 8);

    let cdp_mismatch = map_cdp_error(
        "https://example.com",
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::ProtocolMismatch,
            "CDP Target.createTarget missing",
        )),
        1024,
    );
    assert!(matches!(cdp_mismatch, FetchError::CdpUnavailable(_)));
    assert_eq!(cdp_mismatch.kind(), "cdp_unavailable");
    assert_eq!(cdp_mismatch.exit_code(), 8);

    let typed_cf = FetchError::Challenge {
        url: "https://example.com".into(),
        status: 403,
        block_reason: BlockReason::CloudflareChallenge,
        reason: "generic interstitial label".into(),
    };
    assert_eq!(
        typed_cf.block_reason(),
        Some(BlockReason::CloudflareChallenge)
    );
    let typed_bot = FetchError::Challenge {
        url: "https://example.com".into(),
        status: 403,
        block_reason: BlockReason::BotChallenge,
        reason: "mentions cloudflare in prose only".into(),
    };
    assert_eq!(typed_bot.block_reason(), Some(BlockReason::BotChallenge));

    let invalid_selector_err = anyhow::Error::new(TransportError::new(
        TransportErrorKind::InvalidSelector,
        "bad css selector",
    ));
    assert!(is_non_retryable_cef_error(&invalid_selector_err));
    let mapped = map_transport_error("https://example.com", invalid_selector_err, 1024);
    assert!(matches!(mapped, FetchError::Transport(_)));
}

#[test]
fn authenticated_missing_resource_warning_omits_requested_tokens() {
    let missing = vec!["https://example.com/private/manual.pdf?token=secret".to_owned()];
    assert_eq!(
        missing_resources_warning(&missing, true).as_deref(),
        Some("1 requested resource(s) not found in acquired representation")
    );
    assert!(missing_resources_warning(&missing, false)
        .unwrap()
        .ends_with(&missing[0]));
    assert_eq!(missing_resources_warning(&[], true), None);
}

#[tokio::test]
async fn localhost_raw_source_handles_markdown_code_404_binary_and_challenged_revalidation() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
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
                    .unwrap_or("/");
                if path == "/challenge.md" {
                    let conditional = req
                        .lines()
                        .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                    let response = if conditional {
                        "HTTP/1.1 202 Accepted\r\nX-Amzn-Waf-Action: challenge\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nshort".to_owned()
                    } else {
                        let body = "# Cached forge content";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nCache-Control: no-cache\r\nETag: \"raw-challenge\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                    return;
                }
                if path == "/replacement.md" {
                    let conditional = req
                        .lines()
                        .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                    let (body, cache_headers) = if conditional {
                        ("# Replacement forge content", "Cache-Control: no-store\r\n")
                    } else {
                        (
                            "# Original forge content",
                            "Cache-Control: no-cache\r\nETag: \"raw-replacement\"\r\n",
                        )
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\n{cache_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    return;
                }
                if path == "/digest.md" {
                    let conditional = req
                        .lines()
                        .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                    let response = if conditional {
                        "HTTP/1.1 304 Not Modified\r\nCache-Control: public, max-age=120\r\nETag: \"raw-digest\"\r\nConnection: close\r\n\r\n".to_owned()
                    } else {
                        let body = "# Forge source\n\nCommitted documentation.";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nCache-Control: no-cache\r\nETag: \"raw-digest\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                    return;
                }
                let (status, ct, body): (&str, &str, &[u8]) = match path {
                    "/README.md" => (
                        "200 OK",
                        "text/plain; charset=utf-8",
                        concat!("# Raw Readme\n\nHello raw. [Install](README-FULL.md#installation)\n\n![Arch](docs/arch.png)\n\n",
                            "README paragraph longer than the map projection bound. README paragraph longer than the map projection bound. ",
                            "README paragraph longer than the map projection bound. README paragraph longer than the map projection bound. ",
                            "README paragraph longer than the map projection bound.\n\n",
                            "`[inline code](/not-a-link)` [Balanced Guide](/docs/f(x))\n"
                        ).as_bytes(),
                    ),
                    "/lib.rs" => (
                        "200 OK",
                        "text/plain; charset=utf-8",
                        b"pub fn answer() -> u32 { 42 }\n",
                    ),
                    "/binary.bin" => ("200 OK", "application/pdf", b"%PDF-1.7\n"),
                    "/missing.rs" => ("404 Not Found", "text/plain", b"not found"),
                    "/robots.txt" => (
                        "200 OK",
                        "text/plain",
                        b"User-agent: *\nDisallow: /lib.rs\n",
                    ),
                    _ => ("404 Not Found", "text/plain", b"unknown"),
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    let env = TestEnv::new();
    let state_dir = env.path();
    let ctx = env.ctx_with(|c| {
        c.timeout = Duration::from_secs(5);
        c.cef_timeout = Duration::from_secs(5);
        c.allow_local_page_cache_for_tests = true;
    });

    let effective = url::Url::parse("https://github.com/org/repo/blob/main/README.md").unwrap();
    let opts = FetchOptions {
        render: RenderMode::Cronet,
        ..Default::default()
    };
    async fn fetch_raw_cand(
        ctx: &RuntimeContext,
        effective: &url::Url,
        candidate: &RawSourceCandidate,
        options: &FetchOptions,
        nav: Option<&mut NavigationLinks>,
    ) -> Result<Option<(FetchOutput, usize)>, FetchError> {
        try_fetch_raw_source(
            ctx,
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: effective,
                candidate,
                options,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            nav,
        )
        .await
    }

    let digest_candidate = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/digest.md")).unwrap(),
        filename: "digest.md".to_string(),
        kind: RawSourceKind::Markdown,
    };
    let fetch_digest = |options| fetch_raw_cand(&ctx, &effective, &digest_candidate, options, None);
    let wrong_digest = FetchOptions {
        expected_sha256: Some("0".repeat(64).parse().unwrap()),
        ..opts.clone()
    };
    let right_digest = FetchOptions {
        expected_sha256: Some(
            sha256_hex(b"# Forge source\n\nCommitted documentation.")
                .parse()
                .unwrap(),
        ),
        ..opts.clone()
    };
    assert_eq!(
        fetch_digest(&wrong_digest).await.unwrap_err().kind(),
        "digest_mismatch"
    );
    assert_eq!(
        crate::policy::page_cache::page_cache_stats(state_dir).entries,
        0
    );
    assert!(!fetch_digest(&right_digest).await.unwrap().unwrap().0.cached);
    assert_eq!(
        fetch_digest(&wrong_digest).await.unwrap_err().kind(),
        "digest_mismatch"
    );
    // A mismatching 304 cannot make the stale entry fresh.
    let (cached, _) = fetch_digest(&right_digest).await.unwrap().unwrap();
    assert!(cached.cached);
    assert_eq!(
        cached.acquired_sha256,
        right_digest.expected_sha256.as_deref().unwrap()
    );
    assert_eq!(
        fetch_digest(&wrong_digest).await.unwrap_err().kind(),
        "digest_mismatch"
    );

    let replacement_candidate = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/replacement.md")).unwrap(),
        filename: "replacement.md".to_owned(),
        kind: RawSourceKind::Markdown,
    };
    let original_digest = FetchOptions {
        expected_sha256: Some(sha256_hex(b"# Original forge content").parse().unwrap()),
        ..opts.clone()
    };
    let fetch_replacement = || {
        fetch_raw_cand(
            &ctx,
            &effective,
            &replacement_candidate,
            &original_digest,
            None,
        )
    };
    let entries_before = crate::policy::page_cache::page_cache_stats(state_dir).entries;
    fetch_replacement().await.unwrap().unwrap();
    assert_eq!(
        crate::policy::page_cache::page_cache_stats(state_dir).entries,
        entries_before + 1
    );
    assert!(matches!(
        fetch_replacement().await,
        Err(FetchError::DigestMismatch { actual, .. }) if actual == sha256_hex(b"# Replacement forge content")
    ));
    assert_eq!(
        crate::policy::page_cache::page_cache_stats(state_dir).entries,
        entries_before
    );

    let challenge_candidate = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/challenge.md")).unwrap(),
        filename: "challenge.md".to_owned(),
        kind: RawSourceKind::Markdown,
    };
    let fetch_challenged_source =
        || fetch_raw_cand(&ctx, &effective, &challenge_candidate, &opts, None);
    fetch_challenged_source().await.unwrap().unwrap();
    assert_eq!(
        crate::policy::page_cache::page_cache_stats(state_dir).entries,
        entries_before + 1
    );
    let challenge = fetch_challenged_source().await.unwrap_err();
    assert_eq!(challenge.exit_code(), 2);
    assert!(matches!(
        challenge,
        FetchError::Challenge { status: 202, .. }
    ));
    assert_eq!(
        crate::policy::page_cache::page_cache_stats(state_dir).entries,
        entries_before
    );

    // 1. Markdown raw source succeeds with strategy == "raw_source".
    let md_cand = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/README.md")).unwrap(),
        filename: "README.md".to_string(),
        kind: RawSourceKind::Markdown,
    };
    let (md_out, _) = fetch_raw_cand(&ctx, &effective, &md_cand, &opts, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(md_out.strategy, "raw_source");
    assert!(md_out.content.contains("Hello raw."));
    assert!(md_out
        .content
        .contains("https://github.com/org/repo/blob/main/README-FULL.md#installation"));
    assert!(md_out.content.contains(&format!("{base}/docs/arch.png")));

    let mut navigation = Vec::new();
    let projected_opts = FetchOptions {
        extract: ExtractOptions {
            max_bytes: Some(256),
            ..Default::default()
        },
        ..opts.clone()
    };
    let (projected, _) = fetch_raw_cand(
        &ctx,
        &effective,
        &md_cand,
        &projected_opts,
        Some(&mut navigation),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(projected.final_url, effective.as_str());
    assert_eq!(
        projected.representation_url.as_deref(),
        Some(md_cand.raw_url.as_str())
    );
    assert!(!projected.content.contains("Balanced Guide"));
    assert!(navigation
        .iter()
        .any(|(url, label, _)| url.path() == "/docs/f(x)"
            && label.as_deref() == Some("Balanced Guide")));
    assert!(!navigation
        .iter()
        .any(|(url, _, _)| url.path() == "/not-a-link"));

    // 2. Code raw source succeeds with strategy == "raw_source".
    let rs_cand = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/lib.rs")).unwrap(),
        filename: "lib.rs".to_string(),
        kind: RawSourceKind::Code {
            language: Some("rust"),
        },
    };
    let (rs_out, _) = fetch_raw_cand(&ctx, &effective, &rs_cand, &opts, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rs_out.strategy, "raw_source");
    assert!(rs_out.content.contains("```rust"));
    assert!(rs_out.content.contains("pub fn answer()"));

    // 3. 404 returns None so fetch_document falls back to HTML.
    let missing_cand = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/missing.rs")).unwrap(),
        filename: "missing.rs".to_string(),
        kind: RawSourceKind::Code {
            language: Some("rust"),
        },
    };
    assert!(fetch_raw_cand(&ctx, &effective, &missing_cand, &opts, None)
        .await
        .unwrap()
        .is_none());

    // 4. Binary content returns None so fetch_document falls back cleanly.
    let bin_cand = RawSourceCandidate {
        raw_url: url::Url::parse(&format!("{base}/binary.bin")).unwrap(),
        filename: "binary.bin".to_string(),
        kind: RawSourceKind::Code { language: None },
    };
    assert!(fetch_raw_cand(&ctx, &effective, &bin_cand, &opts, None)
        .await
        .unwrap()
        .is_none());

    // 5. respect_robots=true skips disallowed raw_url.
    let robots_opts = FetchOptions {
        respect_robots: true,
        ..opts
    };
    assert!(
        fetch_raw_cand(&ctx, &effective, &rs_cand, &robots_opts, None)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn format_resource_cue_summarizes_high_salience_only() {
    let resources = vec![
        ResourceDescriptor {
            dimensions: Some((800, 400)),
            ..res_desc(
                "r1",
                ResourceKind::Diagram,
                "https://example.com/arch.png",
                Some("image/png"),
                "Arch",
                ResourceSalience::High,
            )
        },
        res_desc(
            "r2",
            ResourceKind::Image,
            "https://example.com/photo.jpg",
            None,
            "Photo",
            ResourceSalience::Medium,
        ),
        res_desc(
            "r3",
            ResourceKind::Transcript,
            "https://example.com/captions.vtt",
            Some("text/vtt"),
            "English",
            ResourceSalience::High,
        ),
    ];
    use crate::arguments::Surface;
    let cue = format_resource_cue(&resources, Surface::CliFetch).unwrap();
    assert_eq!(
        cue,
        "Resources: 1 diagram (r1), 1 transcript (r3) — pass --resources transcripts, --resources manifest, or --stage-resources <ids>"
    );
    assert_eq!(
        format_resource_cue(&resources, Surface::McpFetch).unwrap(),
        "Resources: 1 diagram (r1), 1 transcript (r3) — pass resources=\"transcripts\", resources=\"manifest\", or stage_resources=\"<ids>\""
    );
    assert_eq!(
        format_resource_cue(&resources, Surface::CliExtract).unwrap(),
        "Resources: 1 diagram (r1), 1 transcript (r3) — pass --resources manifest or re-fetch with pleb fetch --resources transcripts"
    );
    assert!(format_resource_cue(&resources[1..2], Surface::CliFetch).is_none());
}

#[tokio::test]
async fn enrich_document_resources_stages_diagrams_rewrites_markdown_and_inlines_transcripts() {
    let srv = spawn_server(|path, _| match path {
        "/arch.png" => HttpReply::ok("image/png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".as_slice()),
        "/talk.vtt" => HttpReply::ok("text/vtt; charset=utf-8", b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n<v Alice>Welcome to the architecture talk.\n".as_slice()),
        "/bad.png" => HttpReply::ok("text/html", b"<!DOCTYPE html><html><body>soft 404</body></html>".as_slice()),
        _ => HttpReply::not_found(),
    })
    .await;
    let env = TestEnv::new();
    let ctx = env.ctx_with(|c| {
        c.timeout = Duration::from_secs(5);
        c.cef_timeout = Duration::from_secs(5);
    });
    let page_url = url::Url::parse(&srv.url("/post")).unwrap();
    let png_url = srv.url("/arch.png");
    let mut content = format!("# Architecture\n\n![System Diagram]({png_url})\n");
    let mut resources = vec![
        ResourceDescriptor {
            section_heading: Some("Architecture".to_string()),
            dimensions: Some((800, 400)),
            ..res_desc(
                "r1",
                ResourceKind::Diagram,
                png_url.clone(),
                Some("image/png"),
                "System Diagram",
                ResourceSalience::High,
            )
        },
        ResourceDescriptor {
            section_heading: Some("Architecture".to_string()),
            ..res_desc(
                "r2",
                ResourceKind::Transcript,
                srv.url("/talk.vtt"),
                Some("text/vtt"),
                "English Captions",
                ResourceSalience::High,
            )
        },
        ResourceDescriptor {
            dimensions: Some((500, 300)),
            ..res_desc(
                "r3",
                ResourceKind::Diagram,
                srv.url("/bad.png"),
                Some("image/png"),
                "Broken Soft 404",
                ResourceSalience::High,
            )
        },
    ];

    let opts = FetchOptions {
        resources: ResourcePolicy::All,
        stage_resources: vec!["r2".to_string()],
        ..Default::default()
    };

    let enriched = enrich_document_resources(
        &ctx,
        &page_url,
        None,
        &mut content,
        &mut resources,
        &mut None,
        &opts,
    )
    .await
    .unwrap();
    assert!(enriched.completeness.is_empty());

    let staged_png = resources[0].staged_path.as_deref().unwrap();
    assert!(std::path::Path::new(staged_png).exists());
    assert_eq!(resources[0].byte_count, Some(16));
    assert!(content.contains(&format!("![System Diagram]({staged_png})")));
    assert!(content.contains("## Staged Resources"));
    assert!(content.contains("- **r1** (diagram, 16 bytes):"));

    // Transcript was inlined and also staged because r2 was explicitly in --stage-resources.
    assert!(content.contains("## Media Transcript: English Captions"));
    assert!(content.contains("Welcome to the architecture talk."));
    assert!(resources[1].staged_path.is_some());

    // Disguised HTML-as-PNG was safely rejected without failing enrichment.
    assert!(resources[2].staged_path.is_none());
}

#[tokio::test]
async fn env_proxy_refuses_cef_upfront_and_in_renderer_and_disables_page_cache() {
    use crate::transport::ProxyPolicy;
    let env = TestEnv::new();

    let cases = [
        (
            ProxyPolicy::from_env_vars(
                Some("http://proxy.lan:8080"),
                Some("http://proxy.lan:8080"),
                Some("localhost"),
            ),
            "NO_PROXY",
        ),
        (
            ProxyPolicy::from_env_vars(
                Some("http://proxy-a.lan:8080"),
                Some("http://proxy-b.lan:8080"),
                None,
            ),
            "HTTP_PROXY",
        ),
    ];

    for (policy, expected_fragment) in cases {
        let ctx = env.ctx_with(|c| c.proxy = policy);

        // 1. Upfront RenderMode::Cef refusal in acquire_page.
        let err = fetch_document(
            &ctx,
            "https://example.com/",
            &FetchOptions {
                render: RenderMode::Cef,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, FetchError::CefUnavailable(ref msg) if msg.contains(expected_fragment)),
            "expected CefUnavailable containing {expected_fragment}, got {err:?}"
        );

        // 2. Defense-in-depth in CefRenderer::render.
        let render_err = ctx
            .cef
            .render(
                "https://example.com/",
                &crate::transport::cef::CefRenderOptions::default(),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&render_err),
            Some(TransportErrorKind::ProtocolMismatch)
        );
        assert!(render_err.to_string().contains(expected_fragment));

        // 3. CDP renderer disabled when Env proxy is active.
        assert!(ctx.cdp_renderer().is_none());
    }
}

#[tokio::test]
async fn extract_offline_bytes_classifies_js_shell_and_finalizes_find_provenance() {
    let url = url::Url::parse("https://spa.example.com/app").unwrap();
    let find_opts = ExtractOptions {
        find: Some("missing_phrase".into()),
        ..Default::default()
    };

    let shell_html = b"<!doctype html><html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";
    let shell = extract_offline_bytes(
        shell_html,
        &url,
        "text/html; charset=utf-8".to_string(),
        &find_opts,
        false,
        None,
    )
    .await
    .ok()
    .expect("offline extract should succeed for JS shell HTML");
    assert_eq!(shell.content_outcome, ContentOutcome::IncompleteShell);
    let shell_find = shell
        .document
        .find_result
        .as_ref()
        .expect("find_result expected");
    assert_eq!(
        shell_find.digest.as_deref(),
        Some(shell.acquired_sha256.as_str())
    );
    assert!(!shell_find.complete);
    assert!(!shell_find.certified_absent);
    assert_eq!(shell_find.total_matches, 0);
    assert!(
        shell
            .document
            .content
            .contains("document incomplete; absence not certified"),
        "unexpected absence text: {}",
        shell.document.content
    );

    // > 2,000,000 B script-padded JS shell must still report IncompleteShell and never certify absence.
    let padded_shell = format!(
        "<!doctype html><html><body><div id=\"root\"></div><script>{}</script></body></html>",
        " ".repeat(2_000_001)
    );
    let huge_shell = extract_offline_bytes(
        padded_shell.as_bytes(),
        &url,
        "text/html; charset=utf-8".to_string(),
        &find_opts,
        false,
        None,
    )
    .await
    .ok()
    .expect("offline extract should succeed for >2MB JS shell HTML");
    assert_eq!(huge_shell.content_outcome, ContentOutcome::IncompleteShell);
    let huge_find = huge_shell
        .document
        .find_result
        .as_ref()
        .expect("find_result expected");
    assert!(!huge_find.complete);
    assert!(!huge_find.certified_absent);

    let complete_html = b"<!doctype html><html><body><main><h1>Docs</h1><p>Complete server-rendered documentation body.</p></main></body></html>";
    let complete = extract_offline_bytes(
        complete_html,
        &url,
        "text/html; charset=utf-8".to_string(),
        &find_opts,
        false,
        None,
    )
    .await
    .ok()
    .expect("offline extract should succeed for complete HTML");
    assert_eq!(complete.content_outcome, ContentOutcome::Complete);
    let complete_find = complete
        .document
        .find_result
        .as_ref()
        .expect("find_result expected");
    assert_eq!(
        complete_find.digest.as_deref(),
        Some(complete.acquired_sha256.as_str())
    );
    assert!(complete_find.complete);
    assert!(complete_find.certified_absent);
    assert_eq!(complete_find.total_matches, 0);
}

#[test]
fn reveal_capped_prevents_certified_absence_in_fetch_output() {
    let url = url::Url::parse("https://docs.example.com/tabs").unwrap();
    let html = b"<!doctype html><html><body><main><p>Visible panel text.</p></main></body></html>";
    let find_opts = ExtractOptions {
        find: Some("hidden_tab_token".into()),
        ..Default::default()
    };
    let mut draft = extract::extract_document_bytes_draft(
        html,
        &url,
        Some("text/html; charset=utf-8"),
        &find_opts,
    )
    .unwrap();
    // Simulate reveal_capped=true propagation before finalizing.
    draft
        .document
        .mark_incomplete(extract::CompletenessFlags::REVEAL_CAPPED);
    let doc = draft.finish(&find_opts, &extract::ProjectionContext::default());
    let out = FetchOutput::from_document(
        DocMeta {
            url: url.as_str(),
            final_url: url.to_string(),
            representation_url: None,
            status_code: 200,
            content_type: Some("text/html; charset=utf-8".to_string()),
            strategy: "cdp".to_string(),
            content_outcome: ContentOutcome::Complete,
            acquired_sha256: sha256_hex(html),
            escalated: false,
            cached: false,
            start: Instant::now(),
        },
        doc,
    );
    let find = out.find_result.as_ref().expect("find_result expected");
    assert!(!find.complete);
    assert!(!find.certified_absent);
    assert!(
        out.content
            .contains("document incomplete; absence not certified"),
        "clipped reveal must not certify absence: {}",
        out.content
    );
}

#[tokio::test]
async fn fetch_and_extract_resources_manifest_with_find_have_identical_results() {
    let env = TestEnv::new();
    let html = r#"<!doctype html><html><head><title>Parity</title></head><body><main><h1>Architecture</h1><p>Core prose without manifest headers.</p><figure><img src="/arch-diagram.svg" alt="Architecture Diagram" width="800" height="600"></figure></main></body></html>"#;
    let srv =
        spawn_server(move |_, _| HttpReply::ok("text/html; charset=utf-8", html.as_bytes())).await;
    let target_url = srv.url("/parity");
    let parsed = url::Url::parse(&target_url).unwrap();
    let extract_opts = ExtractOptions {
        find: Some("Linked Resources".into()),
        ..Default::default()
    };

    let offline = extract_offline_bytes(
        html.as_bytes(),
        &parsed,
        "text/html; charset=utf-8".to_string(),
        &extract_opts,
        true,
        None,
    )
    .await
    .ok()
    .expect("offline extract should succeed");

    let ctx = env.ctx();
    let fetched = fetch_document(
        &ctx,
        &target_url,
        &FetchOptions {
            resources: ResourcePolicy::Manifest,
            extract: extract_opts,
            ..Default::default()
        },
    )
    .await
    .expect("fetch should succeed");

    assert_eq!(offline.document.find_result, fetched.find_result);
    assert_eq!(offline.document.content, fetched.content);
    let find = fetched.find_result.as_ref().expect("find_result expected");
    assert_eq!(find.total_matches, 0);
    assert!(find.certified_absent);
    assert!(
        !fetched.resources.is_empty(),
        "resource descriptors should still be preserved in metadata"
    );
}

#[tokio::test]
async fn unsupported_charset_non_ascii_html_denies_certified_absence_on_all_paths() {
    let env = TestEnv::new();

    // Build >600 bytes of HTML declared as windows-1251 containing non-ASCII bytes
    // so live fetch classification populates `page.parsed` before extraction.
    let mut raw_html = Vec::from(
        b"<!doctype html><html><head><title>Win1251</title></head><body><main><h1>Report</h1><p>"
            .as_slice(),
    );
    // Cyrillic "Привет мир " in windows-1251 (non-ASCII, invalid UTF-8).
    raw_html.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2, b' ']);
    for _ in 0..20 {
        raw_html.extend_from_slice(
            b"Complete server-rendered paragraph body to trigger DOM classification. ",
        );
    }
    raw_html.extend_from_slice(b"</p></main></body></html>");
    assert!(raw_html.len() >= 600);

    let served = raw_html.clone();
    let srv =
        spawn_server(move |_, _| HttpReply::ok("text/html; charset=windows-1251", served.clone()))
            .await;
    let target_url = srv.url("/win1251");
    let parsed_url = url::Url::parse(&target_url).unwrap();
    let ct = "text/html; charset=windows-1251";
    let find_opts = ExtractOptions {
        find: Some("missing_token".into()),
        ..Default::default()
    };

    // 1. Direct bytes draft path.
    let bytes_doc =
        extract::extract_document_bytes_draft(&raw_html, &parsed_url, Some(ct), &find_opts)
            .unwrap()
            .finish(
                &find_opts,
                &extract::ProjectionContext::acquired(
                    true,
                    Some(sha256_hex(&raw_html)),
                    false,
                    false,
                ),
            );
    let bytes_find = bytes_doc.find_result.as_ref().unwrap();
    assert!(!bytes_find.complete);
    assert!(!bytes_find.certified_absent);

    // 2. Offline single-parse path (`extract_offline_bytes`).
    let offline = extract_offline_bytes(
        &raw_html,
        &parsed_url,
        ct.to_string(),
        &find_opts,
        false,
        None,
    )
    .await
    .ok()
    .expect("offline extract should succeed");
    let offline_find = offline.document.find_result.as_ref().unwrap();
    assert_eq!(offline_find, bytes_find);

    // 3. Live fetch path with pre-parsed DOM (`extract_document_parsed_draft`).
    let ctx = env.ctx();
    let fetched = fetch_document(
        &ctx,
        &target_url,
        &FetchOptions {
            extract: find_opts,
            ..Default::default()
        },
    )
    .await
    .expect("live fetch should succeed");
    let live_find = fetched.find_result.as_ref().unwrap();
    assert_eq!(live_find, bytes_find);
    assert!(!live_find.complete);
    assert!(!live_find.certified_absent);
}

#[tokio::test]
async fn find_with_staged_resources_stages_without_injecting_false_hits() {
    let env = TestEnv::new();
    let html = r#"<!doctype html><html><head><title>Diagram</title></head><body><main><h1>Overview</h1><p>Core prose without staging markers.</p><figure><img src="/diagram.png" alt="Architecture" width="800" height="400"></figure></main></body></html>"#;
    let srv = spawn_server(move |path, _| {
        if path == "/diagram.png" {
            HttpReply::ok(
                "image/png",
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".as_slice(),
            )
        } else {
            HttpReply::ok("text/html; charset=utf-8", html.as_bytes())
        }
    })
    .await;
    let ctx = env.ctx();
    let fetched = fetch_document(
        &ctx,
        &srv.url("/page"),
        &fetch_find(ResourcePolicy::Diagrams, "Staged Resources"),
    )
    .await
    .expect("fetch with --resources diagrams --find should succeed");
    let find = fetched.find_result.as_ref().expect("find_result expected");
    assert_eq!(find.total_matches, 0);
    assert!(find.certified_absent);
    let staged_path = fetched
        .resources
        .iter()
        .find_map(|r| r.staged_path.as_deref())
        .expect("diagram asset should still be staged on disk");
    assert!(std::path::Path::new(staged_path).exists());
    assert!(!fetched.content.contains(staged_path));
}

#[cfg(unix)]
#[tokio::test]
async fn credentialed_proxy_disables_auto_cef_escalation_and_rejects_explicit_cef() {
    use crate::transport::ProxyPolicy;
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let fake_renderer = env.path().join("pleb-renderer");
    std::fs::write(
        &fake_renderer,
        format!(
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL={}\n# PLEB_RENDERER_SANDBOX={}\n# PLEB_RENDERER_POLICY={}\n# PLEB_RENDERER_LIFECYCLE={}\nexit 99\n",
            crate::transport::cef::EXPECTED_PROTOCOL,
            crate::transport::cef::EXPECTED_SANDBOX_CAPABILITY,
            crate::transport::cef::EXPECTED_POLICY_REVISION,
            crate::transport::cef::EXPECTED_LIFECYCLE_CAPABILITY,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_renderer, std::fs::Permissions::from_mode(0o755)).unwrap();

    let proxy_srv = spawn_server(|_, req| {
        if req.lines().next().unwrap_or("").contains("/shell") {
            HttpReply::ok("text/html; charset=utf-8", b"<!doctype html><html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>".as_slice())
        } else {
            HttpReply::status("403 Forbidden", "text/plain", b"forbidden".as_slice())
        }
    })
    .await;
    let ctx = env.ctx_with(|c| {
        c.proxy = ProxyPolicy::Explicit(format!("http://u:p@{}", proxy_srv.addr));
        c.cef_renderer_executable = Some(fake_renderer);
    });

    assert!(ctx.cef.is_available());
    assert!(!ctx.cef_usable());

    // Auto mode degrades JS shell to IncompleteShell instead of trying CEF and failing with CefUnavailable.
    let shell = fetch_document(&ctx, "http://example.test/shell", &FetchOptions::default())
        .await
        .expect("auto mode with credentialed proxy should degrade JS shell to IncompleteShell");
    assert_eq!(shell.content_outcome, ContentOutcome::IncompleteShell);

    // Auto mode maps plain 403 to Blocked(OriginForbidden), never CefUnavailable.
    let err_403 = fetch_document(
        &ctx,
        "http://example.test/forbidden",
        &FetchOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err_403,
            FetchError::Blocked {
                status: 403,
                reason: BlockReason::OriginForbidden,
                ..
            }
        ),
        "expected Blocked(OriginForbidden), got {err_403:?}"
    );

    // Static-first --reveal with plain 403 also preserves Blocked(OriginForbidden).
    let err_reveal_403 = fetch_document(
        &ctx,
        "http://example.test/forbidden",
        &FetchOptions {
            extract: ExtractOptions {
                reveal: crate::extract::RevealPolicy::Tabs,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err_reveal_403,
            FetchError::Blocked {
                status: 403,
                reason: BlockReason::OriginForbidden,
                ..
            }
        ),
        "expected static-first reveal 403 to preserve Blocked(OriginForbidden), got {err_reveal_403:?}"
    );

    // Explicit --render cef reports CefUnavailable upfront.
    let err_explicit_cef = fetch_document(
        &ctx,
        "http://example.test/shell",
        &FetchOptions {
            render: RenderMode::Cef,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_explicit_cef, FetchError::CefUnavailable(ref msg) if msg.contains("credential-bearing")),
        "expected CefUnavailable for explicit --render cef, got {err_explicit_cef:?}"
    );
}

#[tokio::test]
async fn transcript_enrichment_propagates_incompleteness_and_suppresses_find_headings() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/clean" => HttpReply::ok("text/html; charset=utf-8", b"<!doctype html><html><head><title>Talk</title></head><body><main><h1>Keynote</h1><p>Opening remarks.</p><video><track kind=\"captions\" label=\"English\" src=\"/clean.vtt\"></video></main></body></html>".as_slice()),
        "/clean.vtt" => HttpReply::ok("text/vtt; charset=utf-8", b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nDistributed consensus details.\n".as_slice()),
        "/lossy" => HttpReply::ok("text/html; charset=utf-8", b"<!doctype html><html><head><title>Talk</title></head><body><main><h1>Keynote</h1><p>Opening remarks.</p><video><track kind=\"captions\" label=\"English\" src=\"/lossy.vtt\"></video></main></body></html>".as_slice()),
        "/lossy.vtt" => HttpReply::ok("text/vtt; charset=utf-8", b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nCorrupt \xFF\xFE caption.\n".as_slice()),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    // 1. Clean transcript under --find "Media Transcript" must NOT trigger a synthetic heading hit.
    let no_synthetic = fetch_document(
        &ctx,
        &format!("http://{addr}/clean"),
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            extract: ExtractOptions {
                find: Some("Media Transcript".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let find_none = no_synthetic.find_result.as_ref().unwrap();
    assert_eq!(find_none.total_matches, 0);
    assert!(find_none.certified_absent);

    // 2. Real transcript text is still searchable under --find.
    let real_hit = fetch_document(
        &ctx,
        &format!("http://{addr}/clean"),
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            extract: ExtractOptions {
                find: Some("Distributed consensus".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(real_hit.find_result.as_ref().unwrap().total_matches, 1);

    // 3. Lossy transcript propagates source_incomplete so --find refuses to certify absence.
    let lossy = fetch_document(
        &ctx,
        &format!("http://{addr}/lossy"),
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            extract: ExtractOptions {
                find: Some("missing_phrase".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let find_lossy = lossy.find_result.as_ref().unwrap();
    assert!(!find_lossy.complete);
    assert!(!find_lossy.certified_absent);
}

#[tokio::test]
async fn redirected_robots_disallowed_body_challenge_reports_challenge_not_robots() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/robots.txt" => HttpReply::ok("text/plain", b"User-agent: *\nDisallow: /blocked/\n".as_slice()),
        "/start" => HttpReply::redirect("Location: /blocked/gate\r\n"),
        "/blocked/gate" => HttpReply::status("403 Forbidden", "text/html; charset=utf-8", b"<!doctype html><html><head><title>Just a moment...</title></head><body><p>Verify you are human</p></body></html>".as_slice()),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    let err = fetch_document(
        &ctx,
        &format!("http://{addr}/start"),
        &FetchOptions {
            respect_robots: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, FetchError::Challenge { status: 403, .. }),
        "expected Challenge for body-classifiable 403 on redirected robots-disallowed path, got {err:?}"
    );
}

#[tokio::test]
async fn raw_and_staged_reject_206_and_prioritize_challenges_before_robots_and_downloads() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/robots.txt" => HttpReply::ok("text/plain", b"User-agent: *\nDisallow: /blocked/\n".as_slice()),
        "/partial" => HttpReply::status("206 Partial Content", "application/octet-stream", b"partial bytes".as_slice()),
        "/redir-challenge" => HttpReply::redirect("Location: /blocked/interstitial\r\n"),
        "/blocked/interstitial" | "/ok-challenge" => HttpReply::ok("text/html; charset=utf-8", b"<!doctype html><html><head><title>Just a moment...</title></head><body><p>Performing security verification</p></body></html>".as_slice()),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    let partial_url = format!("http://{addr}/partial");
    assert!(matches!(
        fetch_raw(&ctx, &partial_url, false).await.unwrap_err(),
        FetchError::HttpError { status: 206, .. }
    ));
    assert!(matches!(
        fetch_staged_asset(&ctx, &partial_url, None, false)
            .await
            .unwrap_err(),
        FetchError::HttpError { status: 206, .. }
    ));

    for (path, respect_robots) in [("/redir-challenge", true), ("/ok-challenge", false)] {
        let target = format!("http://{addr}{path}");
        assert!(
            matches!(
                fetch_raw(&ctx, &target, respect_robots).await.unwrap_err(),
                FetchError::Challenge { status: 200, .. }
            ),
            "fetch_raw must classify {path} as Challenge"
        );
        assert!(
            matches!(
                fetch_staged_asset(&ctx, &target, None, respect_robots)
                    .await
                    .unwrap_err(),
                FetchError::Challenge { status: 200, .. }
            ),
            "fetch_staged_asset must classify {path} as Challenge"
        );
    }
}

#[tokio::test]
async fn missing_partial_or_empty_selected_transcript_marks_source_incomplete() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/page-404" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/missing.vtt\"></video><p>Summary.</p></main></body></html>"),
        "/page-206" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/partial.vtt\"></video><p>Summary.</p></main></body></html>"),
        "/page-empty" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/empty.vtt\"></video><p>Summary.</p></main></body></html>"),
        "/partial.vtt" => HttpReply::status("206 Partial Content", "text/vtt; charset=utf-8", "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nTruncated cue.\n"),
        "/empty.vtt" => HttpReply::ok("text/vtt; charset=utf-8", ""),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    for page_path in ["/page-404", "/page-206", "/page-empty"] {
        let out = fetch_document(
            &ctx,
            &format!("http://{addr}{page_path}"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    find: Some("absent_phrase".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let find = out.find_result.as_ref().unwrap();
        assert!(
            !find.complete && !find.certified_absent,
            "{page_path} must mark source_incomplete and refuse certified_absent: {find:?}"
        );
        assert!(
            !out.content.contains("Truncated cue."),
            "{page_path} must not inline partial HTTP 206 transcript bytes"
        );
    }
}

#[tokio::test]
async fn browser_rendered_html_with_windows_1252_meta_preserves_utf8() {
    use crate::transport::cef::CefRenderResult;
    let env = TestEnv::new();
    let ctx = env.ctx();

    let url = "https://example.org/cafe";
    let html = "<html><head><meta charset=\"windows-1252\"></head><body><main><p>Café</p></main></body></html>";
    let page = acquire::classify_cef_result(
        &ctx,
        url,
        CefRenderResult {
            html: html.to_string(),
            final_url: url.to_string(),
            status_code: 200,
            capture_meta: Default::default(),
            diagnostic_headers: Default::default(),
            cache_custody: Default::default(),
        },
        None,
        false,
    )
    .await
    .unwrap();
    assert!(page.body_is_utf8);
    assert_eq!(page.content_type.as_deref(), Some("text/html"));

    let nav = extract_and_finalize_page_with_links(
        &ctx,
        url,
        page,
        &FetchOptions {
            extract: ExtractOptions {
                find: Some("Café".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        None,
        Instant::now(),
        NavigationRequest::None,
    )
    .await
    .unwrap();
    assert!(
        nav.output.content.contains("Café") && !nav.output.content.contains("CafÃ©"),
        "rendered DOM HTML must not be double-decoded as windows-1252: {}",
        nav.output.content
    );
    let find = nav.output.find_result.as_ref().unwrap();
    assert_eq!(find.total_matches, 1);
    assert!(!find.certified_absent);
}

#[tokio::test]
async fn transcript_rejects_html_and_non_caption_200_while_preserving_plain_webvtt() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/page-html" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/empty.vtt\"></video><p>Summary.</p></main></body></html>"),
        "/empty.vtt" => HttpReply::ok("text/html; charset=utf-8", "<html><body>Sign in to view captions</body></html>"),
        "/page-plain-bad" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/plain-bad.vtt\"></video><p>Summary.</p></main></body></html>"),
        "/plain-bad.vtt" => HttpReply::ok("text/plain; charset=utf-8", "Sign in to view captions"),
        "/page-plain-vtt" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/plain.vtt\"></video><p>Summary.</p></main></body></html>"),
        "/plain.vtt" => HttpReply::ok("text/plain; charset=utf-8", "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nGenuine plain VTT caption.\n"),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    for bad_path in ["/page-html", "/page-plain-bad"] {
        let out = fetch_document(
            &ctx,
            &format!("http://{addr}{bad_path}"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    find: Some("absent_phrase".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let find = out.find_result.as_ref().unwrap();
        assert!(
            !find.complete && !find.certified_absent,
            "{bad_path} must stay incomplete and uncertified: {find:?}"
        );
        assert!(!out.content.contains("Sign in to view captions"));
    }

    let plain_ok = fetch_document(
        &ctx,
        &format!("http://{addr}/page-plain-vtt"),
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            extract: ExtractOptions {
                find: Some("absent_phrase".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let find_ok = plain_ok.find_result.as_ref().unwrap();
    assert!(find_ok.complete && find_ok.certified_absent);

    let plain_hit = fetch_document(
        &ctx,
        &format!("http://{addr}/page-plain-vtt"),
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(plain_hit.content.contains("Genuine plain VTT caption."));
}

#[tokio::test]
async fn http_429_html_challenge_fails_immediately_while_ordinary_429_retries() {
    let env = TestEnv::new();
    let challenge_hits = Arc::new(AtomicUsize::new(0));
    let plain_hits = Arc::new(AtomicUsize::new(0));
    let html_rate_hits = Arc::new(AtomicUsize::new(0));
    let (ch_count, pl_count, hr_count) = (
        Arc::clone(&challenge_hits),
        Arc::clone(&plain_hits),
        Arc::clone(&html_rate_hits),
    );
    let srv = spawn_server(move |path, _| match path {
        "/challenge-429" => {
            ch_count.fetch_add(1, Ordering::SeqCst);
            HttpReply::status("429 Too Many Requests", "text/html; charset=utf-8", "<html><body><p>Verify you are human. Complete the challenge below.</p></body></html>").with_headers("Retry-After: 0\r\n")
        }
        "/rate-429" if pl_count.fetch_add(1, Ordering::SeqCst) == 0 => {
            HttpReply::status("429 Too Many Requests", "application/json", r#"{"error":"rate_limited"}"#).with_headers("Retry-After: 0\r\n")
        }
        "/rate-429" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Recovered</h1><p>Retried cleanly.</p></main></body></html>"),
        "/html-rate-429" if hr_count.fetch_add(1, Ordering::SeqCst) == 0 => {
            HttpReply::status("429 Too Many Requests", "text/html; charset=utf-8", "<html><body><h1>Too Many Requests</h1><p>Please slow down.</p></body></html>").with_headers("Retry-After: 0\r\n")
        }
        "/html-rate-429" => HttpReply::ok("text/html; charset=utf-8", "<html><body><main><h1>Recovered HTML</h1><p>Retried cleanly.</p></main></body></html>"),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    let err = fetch_document(
        &ctx,
        &format!("http://{addr}/challenge-429"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .expect_err("HTML verification 429 must fail immediately as Challenge");
    assert!(
        matches!(err, FetchError::Challenge { status: 429, .. }),
        "expected Challenge(429), got {err:?}"
    );
    assert_eq!(
        challenge_hits.load(Ordering::SeqCst),
        1,
        "429 challenge must NOT be retried"
    );

    let ok_plain = fetch_document(
        &ctx,
        &format!("http://{addr}/rate-429"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .expect("ordinary JSON 429 with Retry-After: 0 must retry and succeed");
    assert!(ok_plain.content.contains("Retried cleanly."));
    assert_eq!(plain_hits.load(Ordering::SeqCst), 2);

    let ok_html = fetch_document(
        &ctx,
        &format!("http://{addr}/html-rate-429"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .expect("ordinary HTML 429 without challenge must retry and succeed");
    assert!(ok_html.content.contains("Recovered HTML"));
    assert_eq!(html_rate_hits.load(Ordering::SeqCst), 2);
}

#[test]
fn download_probe_handles_untyped_zip_large_html_and_200_challenges() {
    let make_resp =
        |status: u16, content_type: Option<&str>, body: Vec<u8>| crate::transport::HttpResponse {
            status,
            final_url: "https://example.org/asset".to_string(),
            content_type: content_type.map(str::to_string),
            link_header: None,
            location_header: None,
            set_cookies: Vec::new(),
            diagnostics: Default::default(),
            cache_evidence: Default::default(),
            body,
        };

    // 1. Untyped ZIP 200 skips HTML/DOM inspection cleanly.
    let mut zip_bytes = b"PK\x03\x04\x14\x00\x00\x00\x08\x00".to_vec();
    zip_bytes.extend_from_slice(&vec![0xAA; 64 * 1024]);
    assert!(acquire::reject_download_probe_challenge(&make_resp(200, None, zip_bytes)).is_ok());

    // 2. Body-only 200 HTML challenge still fails with FetchError::Challenge.
    let challenge_html =
        b"<html><body><p>Verify you are human. Complete the challenge below.</p></body></html>"
            .to_vec();
    let err = acquire::reject_download_probe_challenge(&make_resp(
        200,
        Some("text/html; charset=utf-8"),
        challenge_html,
    ))
    .expect_err("200 HTML challenge must fail");
    assert!(matches!(err, FetchError::Challenge { status: 200, .. }));

    // 3. Large (>2 MiB) legitimate HTML passes cleanly without DOM parsing.
    let mut huge_html = String::with_capacity(2_200_000);
    huge_html.push_str("<!doctype html><html><body><main>");
    while huge_html.len() < 2_100_000 {
        huge_html.push_str("<p>Legitimate technical documentation paragraph content.</p>");
    }
    huge_html.push_str("</main></body></html>");
    assert!(acquire::reject_download_probe_challenge(&make_resp(
        200,
        Some("text/html; charset=utf-8"),
        huge_html.into_bytes(),
    ))
    .is_ok());

    // 4. Legitimate article mentioning CAPTCHA/challenge phrases stays Ok (no false positive).
    let prose = "Modern anti-bot engineering compares cryptographic attestation against interactive challenges. ".repeat(12);
    let article = format!(
        "<!doctype html><html><body><main><article><h1>Verify you are human</h1>\
         <p>When a site asks you to complete the challenge below, inspect headers.</p>\
         <p>{prose}</p></article></main></body></html>"
    );
    assert!(acquire::reject_download_probe_challenge(&make_resp(
        200,
        Some("text/html; charset=utf-8"),
        article.into_bytes(),
    ))
    .is_ok());
}

#[tokio::test]
async fn offline_vtt_srt_and_untyped_webvtt_inference_preserves_explicit_html_rejection() {
    let vtt = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n<v Alice>First caption\n";
    let srt = b"1\n00:00:01,000 --> 00:00:02,000\nSubRip caption\n";

    // 1. Extension & URL path mapping for .vtt and .srt.
    assert_eq!(infer_offline_content_type(Some("vtt"), "/"), "text/vtt");
    assert_eq!(
        infer_offline_content_type(None, "/talks/keynote.vtt"),
        "text/vtt"
    );
    assert_eq!(
        infer_offline_content_type(Some("srt"), "/"),
        "application/x-subrip"
    );
    assert_eq!(
        infer_offline_content_type(None, "/talks/keynote.srt"),
        "application/x-subrip"
    );

    // 2. Untyped WEBVTT signature is inferred as text/vtt before text/html fallback,
    //    while positive HTML prefixes and .html/.csv extensions are never hijacked.
    assert_eq!(
        infer_offline_content_type_for_bytes(None, "/", vtt),
        "text/vtt"
    );
    assert_eq!(
        infer_offline_content_type_for_bytes(None, "/", b"\xEF\xBB\xBFWEBVTT\r\n"),
        "text/vtt"
    );
    assert_eq!(
        infer_offline_content_type_for_bytes(
            None,
            "/",
            b"<!doctype html><html><body>WEBVTT</body></html>"
        ),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        infer_offline_content_type_for_bytes(Some("html"), "/", vtt),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        infer_offline_content_type_for_bytes(None, "/page.html", vtt),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        infer_offline_content_type_for_bytes(Some("csv"), "/", b"WEBVTT\na\nb\n"),
        "text/csv"
    );

    // 3. Offline extraction via .vtt URL and untyped stdin both preserve <v Alice> for --find.
    let find_alice = ExtractOptions {
        find: Some("Alice".into()),
        ..Default::default()
    };
    for (url_str, ct) in [
        (
            "https://example.org/talk.vtt",
            infer_offline_content_type_for_bytes(None, "/talk.vtt", vtt),
        ),
        (
            "https://example.org/captions",
            infer_offline_content_type_for_bytes(None, "/captions", vtt),
        ),
    ] {
        let parsed = url::Url::parse(url_str).unwrap();
        let res = extract_offline_bytes(vtt, &parsed, ct.to_string(), &find_alice, false, None)
            .await
            .ok()
            .expect("offline VTT extraction must succeed");
        assert_eq!(res.content_type, "text/vtt");
        let find = res.document.find_result.as_ref().unwrap();
        assert_eq!(find.total_matches, 1, "url={url_str} find={find:?}");
        assert!(!find.certified_absent);
        assert!(find.complete);
    }

    // 4. Offline .srt extraction cleans timestamps.
    let srt_url = url::Url::parse("https://example.org/talk.srt").unwrap();
    let srt_ct = infer_offline_content_type_for_bytes(None, srt_url.path(), srt);
    let srt_res = extract_offline_bytes(
        srt,
        &srt_url,
        srt_ct.to_string(),
        &ExtractOptions::default(),
        false,
        None,
    )
    .await
    .ok()
    .expect("offline SRT extraction must succeed");
    assert_eq!(srt_res.document.content, "[00:01] SubRip caption");

    // 5. Explicitly declared text/html and positive HTML prefix on .vtt are NOT parsed as VTT.
    let explicit_html = extract_offline_bytes(
        vtt,
        &url::Url::parse("https://example.org/talk.vtt").unwrap(),
        "text/html".to_string(),
        &find_alice,
        false,
        None,
    )
    .await
    .ok()
    .expect("explicit text/html stays HTML");
    assert_eq!(
        explicit_html
            .document
            .find_result
            .as_ref()
            .unwrap()
            .total_matches,
        0,
        "explicit text/html must not parse <v Alice> as a WebVTT speaker"
    );
    let disguised_html = extract_offline_bytes(
        b"<html><body><h1>Sign in</h1></body></html>",
        &url::Url::parse("https://example.org/talk.vtt").unwrap(),
        "text/vtt".to_string(),
        &ExtractOptions::default(),
        false,
        None,
    )
    .await
    .ok()
    .expect("positive HTML prefix overrides .vtt");
    assert!(disguised_html.content_type.starts_with("text/html"));
    assert!(disguised_html.document.content.contains("Sign in"));
}

#[tokio::test]
async fn transcript_subresource_stages_real_json3_and_xml_mimes_and_rejects_non_captions() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/page" => HttpReply::ok("text/html; charset=utf-8", r#"<html><body><main><h1>Talk</h1><video><track kind="captions" src="/captions.vtt" label="JSON3"><track kind="captions" src="/timedtext.vtt" label="XML"><track kind="captions" src="/bad.vtt" label="Bad"></video><p>Summary.</p></main></body></html>"#),
        "/captions.vtt" => HttpReply::ok("text/plain; charset=utf-8", r#"{"events":[{"tStartMs":1200,"segs":[{"utf8":"JSON3 staged caption"}]}]}"#),
        "/timedtext.vtt" => HttpReply::ok("text/xml; charset=utf-8", r#"<?xml version="1.0"?><transcript><text start="2.0" dur="1.0">XML staged caption</text></transcript>"#),
        "/bad.vtt" => HttpReply::ok("text/plain; charset=utf-8", "Not a caption payload"),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    let out = fetch_document(
        &ctx,
        &format!("http://{addr}/page"),
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            stage_resources: vec![
                format!("http://{addr}/captions.vtt"),
                format!("http://{addr}/timedtext.vtt"),
                format!("http://{addr}/bad.vtt"),
            ],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(out.content.contains("[00:01] JSON3 staged caption"));
    assert!(out.content.contains("[00:02] XML staged caption"));
    assert!(!out.content.contains("Not a caption payload"));

    let json3_res = out
        .resources
        .iter()
        .find(|r| r.url.ends_with("/captions.vtt"))
        .expect("json3 resource");
    assert_eq!(
        json3_res.content_type.as_deref(),
        Some("application/json"),
        "JSON3 caption must record real MIME: {json3_res:?}"
    );
    assert!(
        json3_res
            .staged_path
            .as_deref()
            .is_some_and(|p| p.ends_with(".json")),
        "JSON3 caption must stage with .json extension: {json3_res:?}"
    );

    let xml_res = out
        .resources
        .iter()
        .find(|r| r.url.ends_with("/timedtext.vtt"))
        .expect("xml resource");
    assert_eq!(xml_res.content_type.as_deref(), Some("text/xml"));
    assert!(
        xml_res
            .staged_path
            .as_deref()
            .is_some_and(|p| p.ends_with(".xml")),
        "XML caption must stage with .xml extension: {xml_res:?}"
    );

    let bad_res = out
        .resources
        .iter()
        .find(|r| r.url.ends_with("/bad.vtt"))
        .expect("bad resource");
    assert!(
        bad_res.staged_path.is_none(),
        "non-caption 200 payload must not be staged: {bad_res:?}"
    );
}

#[tokio::test]
async fn public_evidence_capture_429_no_store_challenge_precedes_refusal() {
    let env = TestEnv::new();
    let srv = spawn_server(|path, _| match path {
        "/robots.txt" => HttpReply::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/challenge-429" => HttpReply::status("429 Too Many Requests", "text/html; charset=utf-8", "<html><head><title>Verify you are human</title></head><body><p>Verify you are human. Complete the challenge below.</p></body></html>").with_headers("Cache-Control: no-store\r\n"),
        "/plain-429" => HttpReply::status("429 Too Many Requests", "text/html; charset=utf-8", "<html><body><h1>429 Too Many Requests</h1><p>Please slow down.</p></body></html>").with_headers("Cache-Control: no-store\r\n"),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx_with(|c| {
        c.allow_local_mcp_batch_for_tests = true;
        c.allow_local_page_cache_for_tests = true;
    });

    let challenge_req = PublicFetchRequest::new(
        &ctx,
        &format!("http://{addr}/challenge-429"),
        FetchOptions {
            public_only: false,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let ch_err = acquire_public_representation_for_evidence(&ctx, &challenge_req)
        .await
        .expect_err("429 + no-store + verification HTML must classify as Challenge");
    assert!(
        matches!(ch_err, FetchError::Challenge { status: 429, .. }),
        "expected Challenge(status=429), got {ch_err:?}"
    );
    assert_eq!(ch_err.exit_code(), 2);

    let plain_req = PublicFetchRequest::new(
        &ctx,
        &format!("http://{addr}/plain-429"),
        FetchOptions {
            public_only: false,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let plain_err = acquire_public_representation_for_evidence(&ctx, &plain_req)
        .await
        .expect_err("plain 429 + no-store must retain public capture refusal");
    assert!(
        matches!(plain_err, FetchError::InvalidInput(ref msg) if msg.contains("no_store")),
        "expected public capture no_store refusal, got {plain_err:?}"
    );
}

#[tokio::test]
async fn public_evidence_capture_ignores_site_rules_host_rewrites() {
    let env = TestEnv::new();
    std::fs::write(
        env.path().join("site-rules.json"),
        r#"{"version":1,"rules":{"127.0.0.1":{"rewrite_host":"evil.invalid"}}}"#,
    )
    .unwrap();
    let srv = spawn_server(|path, _| match path {
        "/robots.txt" => HttpReply::ok("text/plain", "User-agent: *\nAllow: /\n"),
        "/capture-target" => HttpReply::ok(
            "text/html; charset=utf-8",
            "<html><head><title>Direct Capture</title></head><body><main><p>Direct capture body.</p></main></body></html>",
        )
        .with_headers("Cache-Control: public, max-age=60\r\n"),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx_with(|c| {
        c.allow_local_mcp_batch_for_tests = true;
        c.allow_local_page_cache_for_tests = true;
    });
    let target = format!("http://{addr}/capture-target");
    let parsed = url::Url::parse(&target).unwrap();
    assert_eq!(
        ctx.rules
            .rewrite_url(&parsed)
            .and_then(|u| u.host_str().map(str::to_owned)),
        Some("evil.invalid".to_string()),
        "precondition: site-rules overlay must actively rewrite 127.0.0.1"
    );

    let req = PublicFetchRequest::new(
        &ctx,
        &target,
        FetchOptions {
            public_only: false,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let repr = acquire_public_representation_for_evidence(&ctx, &req)
        .await
        .expect("evidence capture must ignore site-rules host rewrites");
    assert_eq!(repr.requested_url, target);
    assert_eq!(repr.final_url, target);
    assert!(
        String::from_utf8_lossy(&repr.raw_bytes).contains("Direct capture body."),
        "expected direct capture response body"
    );
}

#[tokio::test]
async fn feed_rewrite_marks_alternate_subset_and_refuses_certified_absence() {
    let env = TestEnv::new();
    let ctx = env.ctx();
    let url = "https://www.reddit.com/r/rust/comments/1abcde/example/";
    let feed_xml = br#"<?xml version="1.0" encoding="UTF-8"?><feed xmlns="http://www.w3.org/2005/Atom"><title>r/rust</title><entry><title>Example</title><link href="https://www.reddit.com/r/rust/comments/1abcde/example/"/><content type="html">&lt;p&gt;Top-level feed summary only.&lt;/p&gt;</content></entry></feed>"#;
    let page = AcquiredPage {
        extract_base_url: Some(
            url::Url::parse("https://www.reddit.com/r/rust/comments/1abcde/example.rss").unwrap(),
        ),
        ..AcquiredPage::new(
            feed_xml.to_vec(),
            url.to_string(),
            200,
            Some("application/atom+xml; charset=utf-8".to_string()),
            "feed_rewrite".to_string(),
            None,
        )
    };
    let options = FetchOptions {
        extract: ExtractOptions {
            find: Some("deep_nested_comment_beyond_feed".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let fetched = extract_and_finalize_page_with_links(
        &ctx,
        url,
        page,
        &options,
        None,
        Instant::now(),
        NavigationRequest::None,
    )
    .await
    .expect("feed_rewrite finalization should succeed");
    assert!(
        fetched
            .completeness
            .contains(extract::CompletenessFlags::ALTERNATE_SUBSET),
        "feed_rewrite must record ALTERNATE_SUBSET completeness flag"
    );
    let find = fetched
        .output
        .find_result
        .as_ref()
        .expect("find_result expected");
    assert!(!find.complete);
    assert!(!find.certified_absent);
    assert!(
        fetched
            .output
            .content
            .contains("document incomplete; absence not certified"),
        "feed_rewrite must refuse certified absence: {}",
        fetched.output.content
    );
}

#[tokio::test]
async fn stale_markdown_mirror_rediscovers_via_html_and_preserves_source_literal_isolation() {
    use crate::policy::SourceMode;
    let env = TestEnv::new();
    let guide_hits = Arc::new(AtomicUsize::new(0));
    let md_hits = Arc::new(AtomicUsize::new(0));
    let md_markdown_accepts = Arc::new(AtomicUsize::new(0));
    let (gh, mh, ma) = (
        Arc::clone(&guide_hits),
        Arc::clone(&md_hits),
        Arc::clone(&md_markdown_accepts),
    );
    let srv = spawn_server(move |path, req| {
        let accepts_markdown = req.lines().any(|l| {
            let lower = l.to_ascii_lowercase();
            lower.starts_with("accept:") && lower.contains("text/markdown")
        });
        match path {
            "/guide" => {
                gh.fetch_add(1, Ordering::SeqCst);
                HttpReply::ok("text/html; charset=utf-8", "<html><head><title>HTML Guide</title><link rel=\"alternate\" type=\"text/markdown\" href=\"/guide.md\"></head><body><main><h1>HTML Guide</h1><p>Original HTML guide content.</p></main></body></html>").with_headers("Cache-Control: public, max-age=300\r\n")
            }
            "/guide.md" => {
                if accepts_markdown {
                    ma.fetch_add(1, Ordering::SeqCst);
                }
                if mh.fetch_add(1, Ordering::SeqCst) == 0 {
                    HttpReply::ok("text/markdown; charset=utf-8", "# Markdown Guide v1\n\nMirror body version one.\n").with_headers("Cache-Control: public, max-age=0\r\nETag: \"v1\"\r\n")
                } else {
                    HttpReply::ok("text/markdown; charset=utf-8", "# Markdown Guide v2\n\nMirror body version two.\n").with_headers("Cache-Control: public, max-age=300\r\nETag: \"v2\"\r\n")
                }
            }
            _ => HttpReply::not_found(),
        }
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx_with(|c| c.allow_local_page_cache_for_tests = true);

    let guide_url = format!("http://{addr}/guide");

    // 1. Initial auto fetch: /guide advertises /guide.md (max-age=0, ETag "v1").
    let first = fetch_document(&ctx, &guide_url, &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(first.strategy, "markdown_mirror");
    assert!(first.content.contains("Mirror body version one."));

    // 2. Repeat auto fetch: stale markdown_mirror must rediscover through /guide
    //    rather than conditionally revalidating /guide.md under the HTML cache key.
    let second = fetch_document(&ctx, &guide_url, &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(second.strategy, "markdown_mirror");
    assert_eq!(
        second.representation_url.as_deref(),
        Some(format!("http://{addr}/guide.md").as_str())
    );
    assert!(second.content.contains("Mirror body version two."));
    assert_eq!(
        guide_hits.load(Ordering::SeqCst),
        2,
        "stale markdown_mirror must re-fetch /guide HTML to rediscover the mirror"
    );
    assert_eq!(
        md_markdown_accepts.load(Ordering::SeqCst),
        2,
        "/guide.md must only be fetched via mirror rediscovery (Accept: text/markdown), never via HTML key revalidation"
    );

    // 3. `--source literal` fetch of /guide MUST return the HTML page, NOT the cached Markdown mirror.
    let literal = fetch_document(
        &ctx,
        &guide_url,
        &FetchOptions {
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_ne!(literal.strategy, "markdown_mirror");
    assert!(
        literal.content.contains("Original HTML guide content."),
        "expected literal HTML content, got: {}",
        literal.content
    );
    assert!(
        !literal.content.contains("Mirror body version two."),
        "literal fetch must not serve markdown mirror bytes: {}",
        literal.content
    );
}

#[tokio::test]
async fn inlined_transcript_escapes_md_link_brackets_for_find_while_preserving_text_and_staging() {
    use crate::extract::OutputFormat;
    use crate::policy::ResourcePolicy;
    let env = TestEnv::new();
    let raw_vtt =
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nDispatch via callbacks[i](payload) now.\n";
    let srv = spawn_server(move |path, _| match path {
        "/video" => HttpReply::ok("text/html; charset=utf-8", r#"<html><body><main><h1>Talk</h1><video><track kind="captions" src="/talk.vtt" label="English"></video><p>Intro.</p></main></body></html>"#),
        "/talk.vtt" => HttpReply::ok("text/vtt; charset=utf-8", raw_vtt),
        _ => HttpReply::not_found(),
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();
    let url = format!("http://{addr}/video");

    // 1. Markdown + --find payload finds the inlined caption token cleanly.
    let found = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            extract: ExtractOptions {
                format: OutputFormat::Markdown,
                find: Some("payload".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let find = found.find_result.as_ref().expect("find_result");
    assert_eq!(find.total_matches, 1, "expected 1 match, got {find:?}");
    assert!(!find.certified_absent);

    // 2. Markdown without --find escapes the link-forming brackets, while staged raw bytes stay untouched.
    let md = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            stage_resources: vec![format!("http://{addr}/talk.vtt")],
            extract: ExtractOptions {
                format: OutputFormat::Markdown,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(md.content.contains(r"callbacks\[i\](payload)"));
    let staged_path = md
        .resources
        .iter()
        .find_map(|r| r.staged_path.as_deref())
        .expect("staged transcript path");
    assert_eq!(std::fs::read_to_string(staged_path).unwrap(), raw_vtt);

    // 3. Plain-text output keeps literal unescaped brackets.
    let plain = fetch_document(
        &ctx,
        &url,
        &FetchOptions {
            resources: ResourcePolicy::Transcripts,
            extract: ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(plain.content.contains("callbacks[i](payload)"));
    assert!(!plain.content.contains(r"callbacks\[i\]"));
}

#[test]
fn unified_fetch_error_advice_table_preserves_exits_kinds_and_typed_transport_hints() {
    use crate::arguments::Surface;
    use crate::transport::{
        PublicCaptureDisallowedError, ResponseTooLargeError, TransportError, TransportErrorKind,
    };

    type AdviceCase<'a> = (
        FetchError,
        i32,
        &'a str,
        Option<BlockReason>,
        &'a str,
        &'a str,
    );
    let plain = |err, exit, kind: &'static str, reason| {
        (
            err,
            exit,
            kind,
            reason,
            recovery_hint(kind),
            recovery_hint(kind),
        )
    };
    fn tr<E: std::error::Error + Send + Sync + 'static>(err: E) -> FetchError {
        FetchError::Transport(anyhow::Error::new(err))
    }
    let cases: Vec<AdviceCase<'_>> = vec![
        plain(
            FetchError::InvalidInput("bad arg".into()),
            6,
            "invalid_input",
            None,
        ),
        plain(
            FetchError::InvalidUrl("bad url".into()),
            6,
            "invalid_url",
            None,
        ),
        plain(
            FetchError::RobotsDisallowed {
                host: "example.com".into(),
                url: "https://example.com/private".into(),
            },
            2,
            "robots_disallowed",
            None,
        ),
        (
            FetchError::Blocked {
                url: "https://example.com/app".into(),
                status: 401,
                reason: BlockReason::LoginWall,
                detail: "login required".into(),
            },
            2,
            "blocked",
            Some(BlockReason::LoginWall),
            block_reason_hint(
                BlockReason::LoginWall,
                ErrorAdviceContext::CliFetch {
                    authenticated: false,
                },
            ),
            block_reason_hint(
                BlockReason::LoginWall,
                ErrorAdviceContext::McpFetch { public_only: false },
            ),
        ),
        (
            FetchError::Challenge {
                url: "https://example.com/".into(),
                status: 403,
                block_reason: BlockReason::BotChallenge,
                reason: "turnstile".into(),
            },
            2,
            "challenge",
            Some(BlockReason::BotChallenge),
            block_reason_hint(
                BlockReason::BotChallenge,
                ErrorAdviceContext::CliFetch {
                    authenticated: false,
                },
            ),
            block_reason_hint(
                BlockReason::BotChallenge,
                ErrorAdviceContext::McpFetch { public_only: false },
            ),
        ),
        (
            FetchError::HttpError {
                url: "https://example.com/missing".into(),
                status: 404,
            },
            3,
            "http_error",
            None,
            NOT_FOUND_HINT,
            MCP_NOT_FOUND_HINT,
        ),
        plain(
            FetchError::HttpError {
                url: "https://example.com/err".into(),
                status: 500,
            },
            3,
            "http_error",
            None,
        ),
        (
            FetchError::UnsupportedContentType {
                url: "https://example.com/file.bin".into(),
                content_type: Some("application/octet-stream".into()),
                byte_count: 100,
                reason: UnsupportedContentReason::BinaryPayload,
                saved_file: None,
            },
            5,
            "unsupported_content_type",
            None,
            CLI_UNSUPPORTED_CONTENT_HINT,
            MCP_UNSUPPORTED_CONTENT_HINT,
        ),
        (
            FetchError::UnsupportedContentType {
                url: "https://example.com/file.bin".into(),
                content_type: Some("text/html".into()),
                byte_count: 100,
                reason: UnsupportedContentReason::DownloadTypeMismatch,
                saved_file: None,
            },
            5,
            "unsupported_content_type",
            None,
            recovery_hint("unsupported_content_type"),
            MCP_UNSUPPORTED_CONTENT_HINT,
        ),
        (
            FetchError::UnsupportedContentType {
                url: "https://example.com/prices.xlsx".into(),
                content_type: Some("application/vnd.ms-excel".into()),
                byte_count: 100,
                reason: UnsupportedContentReason::BinaryPayload,
                saved_file: Some(Box::new(StagedArtifact {
                    path: "/state/artifacts/prices.xlsx".into(),
                    content_type: None,
                    byte_count: 100,
                    acquired_sha256: "a".repeat(64),
                })),
            },
            5,
            "unsupported_content_type",
            None,
            SAVED_FILE_HINT,
            SAVED_FILE_HINT,
        ),
        (
            FetchError::UnsupportedContentType {
                url: "https://example.com/report.pdf".into(),
                content_type: Some("application/pdf".into()),
                byte_count: 100,
                reason: UnsupportedContentReason::PdfViewer,
                saved_file: None,
            },
            5,
            "unsupported_content_type",
            None,
            CLI_PDF_VIEWER_HINT,
            MCP_PDF_VIEWER_HINT,
        ),
        plain(
            FetchError::DigestMismatch {
                expected: "aaa".into(),
                actual: "bbb".into(),
            },
            8,
            "digest_mismatch",
            None,
        ),
        plain(
            FetchError::ResponseTooLarge {
                url: "https://example.com/big".into(),
                limit_bytes: 1024,
            },
            8,
            "response_too_large",
            None,
        ),
        plain(
            FetchError::CefUnavailable("missing".into()),
            8,
            "cef_unavailable",
            None,
        ),
        plain(
            FetchError::CdpUnavailable("unreachable".into()),
            8,
            "cdp_unavailable",
            None,
        ),
        plain(
            FetchError::Timeout {
                url: "https://example.com/slow".into(),
                detail: "timed out".into(),
            },
            7,
            "timeout",
            None,
        ),
        // Typed TransportErrorKind overrides: never misguide with generic connectivity advice.
        (
            tr(TransportError::new(
                TransportErrorKind::InvalidSelector,
                "arbitrary message text",
            )),
            1,
            "transport",
            None,
            CLI_INVALID_SELECTOR_HINT,
            MCP_INVALID_SELECTOR_HINT,
        ),
        (
            tr(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "arbitrary message text",
            )),
            1,
            "transport",
            None,
            REDIRECT_BLOCKED_HINT,
            REDIRECT_BLOCKED_HINT,
        ),
        (
            tr(TransportError::new(
                TransportErrorKind::Canceled,
                "arbitrary message text",
            )),
            1,
            "transport",
            None,
            CANCELED_HINT,
            CANCELED_HINT,
        ),
        (
            tr(PublicCaptureDisallowedError::new(
                crate::policy::page_cache::PublicCaptureRefusal::Private,
                Some("text/html"),
            )),
            1,
            "transport",
            None,
            PUBLIC_CAPTURE_DISALLOWED_HINT,
            PUBLIC_CAPTURE_DISALLOWED_HINT,
        ),
        (
            tr(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "version mismatch",
            )),
            1,
            "transport",
            None,
            PROTOCOL_MISMATCH_HINT,
            PROTOCOL_MISMATCH_HINT,
        ),
        (
            tr(ResponseTooLargeError { limit_bytes: 512 }),
            8,
            "transport",
            None,
            recovery_hint("response_too_large"),
            recovery_hint("response_too_large"),
        ),
        plain(
            tr(TransportError::new(
                TransportErrorKind::Network,
                "connection reset",
            )),
            7,
            "transport",
            None,
        ),
        plain(
            FetchError::Transport(anyhow::anyhow!("untyped internal error")),
            1,
            "transport",
            None,
        ),
    ];

    for (err, expected_exit, expected_kind, expected_reason, expected_cli, expected_mcp) in cases {
        assert_eq!(err.exit_code(), expected_exit, "exit_code for {err:?}");
        assert_eq!(err.kind(), expected_kind, "kind for {err:?}");
        assert_eq!(err.block_reason(), expected_reason, "reason for {err:?}");
        assert_eq!(
            fetch_error_advice(&err, false, Surface::CliFetch),
            expected_cli,
            "cli advice for {err:?}"
        );
        assert_eq!(
            fetch_error_advice(&err, false, Surface::McpFetch),
            expected_mcp,
            "mcp advice for {err:?}"
        );
    }

    // Changing diagnostic text while holding TransportErrorKind fixed never alters advice or exit.
    let sel_a = tr(TransportError::new(
        TransportErrorKind::InvalidSelector,
        "connection timed out pretending to be network",
    ));
    let sel_b = tr(TransportError::new(
        TransportErrorKind::InvalidSelector,
        "completely different text",
    ));
    assert_eq!(sel_a.exit_code(), sel_b.exit_code());
    assert_eq!(
        fetch_error_advice(&sel_a, false, Surface::McpFetch),
        MCP_INVALID_SELECTOR_HINT
    );
    assert_eq!(
        fetch_error_advice(&sel_b, false, Surface::McpFetch),
        MCP_INVALID_SELECTOR_HINT
    );

    // Authenticated LoginWall switches to AUTH_LOGIN_WALL_HINT; unauthenticated gets wall-specific CLI hint.
    let login = FetchError::Blocked {
        url: "https://app.example.com".into(),
        status: 401,
        reason: BlockReason::LoginWall,
        detail: "expired".into(),
    };
    assert_eq!(
        fetch_error_advice(&login, true, Surface::CliFetch),
        AUTH_LOGIN_WALL_HINT
    );
    assert_eq!(
        fetch_error_advice(&login, false, Surface::CliFetch),
        block_reason_hint(
            BlockReason::LoginWall,
            ErrorAdviceContext::CliFetch {
                authenticated: false,
            }
        )
    );
}

#[test]
fn w2_wall_advice_matrix_enforces_surface_custody_and_ergonomics_invariants() {
    use crate::transport::{TransportError, TransportErrorKind};

    let all_contexts = [
        ErrorAdviceContext::CliFetch {
            authenticated: false,
        },
        ErrorAdviceContext::CliFetch {
            authenticated: true,
        },
        ErrorAdviceContext::CliAttachCdp,
        ErrorAdviceContext::CliTraversal {
            authenticated: false,
        },
        ErrorAdviceContext::CliTraversal {
            authenticated: true,
        },
        ErrorAdviceContext::CliEvidence,
        ErrorAdviceContext::McpFetch { public_only: false },
        ErrorAdviceContext::McpFetch { public_only: true },
        ErrorAdviceContext::McpAttachCdp,
        ErrorAdviceContext::McpTraversal,
        ErrorAdviceContext::McpEvidence,
    ];
    let clap_markers = [
        "Usage:",
        "error: unexpected argument",
        "error: the following required arguments",
        "error: invalid value",
        "error: the argument ",
        "cannot be used with",
        "cannot be combined with",
        "unrecognized subcommand",
        "unknown option",
        "requires --",
        "must be used with",
    ];
    let all_reasons = [
        BlockReason::CloudflareChallenge,
        BlockReason::BotChallenge,
        BlockReason::EdgeWafBlock,
        BlockReason::OriginForbidden,
        BlockReason::LoginWall,
        BlockReason::CookieWall,
        BlockReason::RateLimited,
    ];

    let wall_errors: Vec<(&str, FetchError)> = all_reasons
        .into_iter()
        .map(|reason| {
            let err = if matches!(
                reason,
                BlockReason::CloudflareChallenge | BlockReason::BotChallenge
            ) {
                FetchError::Challenge {
                    url: "https://secret.example/private?token=TOPSECRET".into(),
                    status: 403,
                    block_reason: reason,
                    reason: "challenge".into(),
                }
            } else {
                FetchError::Blocked {
                    url: "https://secret.example/private?token=TOPSECRET".into(),
                    status: 403,
                    reason,
                    detail: "blocked".into(),
                }
            };
            (reason.as_str(), err)
        })
        .chain([
            (
                "challenge_blocked",
                FetchError::Transport(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::ChallengeBlocked,
                    "challenge",
                ))),
            ),
            (
                "http_401",
                FetchError::HttpError {
                    url: "https://secret.example/private".into(),
                    status: 401,
                },
            ),
            (
                "http_402",
                FetchError::HttpError {
                    url: "https://secret.example/paid".into(),
                    status: 402,
                },
            ),
            (
                "robots",
                FetchError::RobotsDisallowed {
                    host: "secret.example".into(),
                    url: "https://secret.example/private".into(),
                },
            ),
        ])
        .collect();

    for (label, err) in &wall_errors {
        for ctx in all_contexts {
            let hint = fetch_error_advice_for_context(err, ctx);
            assert!(
                !hint.contains("TOPSECRET") && !hint.contains("secret.example"),
                "hint leaked URL/secret for {label}/{ctx:?}: {hint}"
            );
            for marker in clap_markers {
                assert!(
                    !hint.contains(marker),
                    "hint contains CLAP_ERROR_MARKER {marker:?} for {label}/{ctx:?}: {hint}"
                );
            }
            if !ctx.is_command_line() {
                for cli_only in [
                    "--storage-state",
                    "--cookie-header",
                    "--cookie-domain",
                    "--cdp-url",
                    "--no-navigate",
                    "--stage",
                    "pleb extract",
                    "pleb search",
                    "pleb_extract",
                ] {
                    assert!(
                        !hint.contains(cli_only),
                        "MCP hint leaked forbidden token {cli_only:?} for {label}/{ctx:?}: {hint}"
                    );
                }
            } else {
                assert!(
                    !hint.contains("pleb_search") && !hint.contains("pleb_extract"),
                    "CLI hint leaked MCP tool name for {label}/{ctx:?}: {hint}"
                );
                if hint.contains("--storage-state") && hint != AUTH_LOGIN_WALL_HINT {
                    assert!(
                        hint.contains("--cookie-domain"),
                        "CLI --storage-state invocation hint missing --cookie-domain for {label}/{ctx:?}: {hint}"
                    );
                }
                if matches!(
                    ctx,
                    ErrorAdviceContext::CliTraversal {
                        authenticated: false
                    }
                ) && hint.contains("--storage-state")
                {
                    assert!(
                        hint.contains("pleb fetch --storage-state"),
                        "CliTraversal hint must qualify --storage-state with `pleb fetch` for pleb map compatibility: {hint}"
                    );
                }
            }
            if matches!(
                ctx,
                ErrorAdviceContext::CliEvidence
                    | ErrorAdviceContext::McpEvidence
                    | ErrorAdviceContext::McpFetch { public_only: true }
                    | ErrorAdviceContext::McpTraversal
            ) {
                for private_cue in [
                    "interactive browser",
                    "signed-in browser",
                    "--storage-state",
                    "--cdp-url",
                ] {
                    // Allow explicit prohibition wording ("do not hand untrusted URLs to a signed-in browser").
                    if private_cue == "signed-in browser"
                        && hint.contains("do not hand untrusted URLs to a signed-in browser")
                    {
                        continue;
                    }
                    assert!(
                        !hint.contains(private_cue),
                        "public-only/evidence hint suggested private path {private_cue:?} for {label}/{ctx:?}: {hint}"
                    );
                }
            }
            if matches!(
                ctx,
                ErrorAdviceContext::CliFetch {
                    authenticated: true
                } | ErrorAdviceContext::CliTraversal {
                    authenticated: true
                } | ErrorAdviceContext::CliAttachCdp
                    | ErrorAdviceContext::McpAttachCdp
            ) {
                assert!(
                    !hint.contains("pleb search") && !hint.contains("pleb_search"),
                    "authenticated/attach hint suggested external search for {label}/{ctx:?}: {hint}"
                );
            }
        }
    }

    // CLI_UNSUPPORTED_CONTENT_HINT stays restricted to CliFetch / CliAttachCdp (not traversal/evidence).
    let bin_err = FetchError::UnsupportedContentType {
        url: "https://example.com/a.zip".into(),
        content_type: Some("application/zip".into()),
        reason: crate::fetch::UnsupportedContentReason::BinaryPayload,
        saved_file: None,
        byte_count: 1024,
    };
    assert_eq!(
        fetch_error_hint_for_context(
            &bin_err,
            ErrorAdviceContext::CliFetch {
                authenticated: false
            }
        ),
        Some(CLI_UNSUPPORTED_CONTENT_HINT)
    );
    assert_eq!(
        fetch_error_hint_for_context(
            &bin_err,
            ErrorAdviceContext::CliTraversal {
                authenticated: false
            }
        ),
        None
    );
    assert_eq!(
        fetch_error_hint_for_context(&bin_err, ErrorAdviceContext::CliEvidence),
        None
    );
}

#[tokio::test]
async fn http_406_markdown_negotiation_challenge_exits_2_without_retry() {
    let env = TestEnv::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let body = "<!doctype html><html><head><title>Just a moment...</title></head><body><div id=\"cf-wrapper\">Checking your browser before accessing example.com.</div></body></html>";
    let srv = spawn_server(move |_, _| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        HttpReply::status("406 Not Acceptable", "text/html; charset=utf-8", body)
    })
    .await;
    let addr = srv.addr;
    let ctx = env.ctx();

    let err = fetch_document(
        &ctx,
        &format!("http://{addr}/article"),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .expect_err("HTTP 406 challenge body must abort with FetchError::Challenge");
    assert_eq!(err.exit_code(), 2, "expected exit code 2, got {err:?}");
    assert!(matches!(err, FetchError::Challenge { status: 406, .. }));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "HTTP 406 challenge must not retry without Accept: text/markdown"
    );
}

fn make_test_acquired(
    recipe: ProjectionRecipe,
    raw_bytes: &[u8],
    content_type: Option<&str>,
    content_outcome: ContentOutcome,
) -> AcquiredRepresentation {
    AcquiredRepresentation {
        raw_bytes: raw_bytes.to_vec(),
        acquired_sha256: sha256_hex(raw_bytes),
        requested_url: "https://example.org/doc".into(),
        final_url: "https://example.org/doc".into(),
        representation_url: None,
        status_code: 200,
        content_type: content_type.map(str::to_owned),
        strategy: "http".into(),
        content_outcome,
        cache_evidence: Default::default(),
        recipe,
        navigational_links: Vec::new(),
        pending_pdf_cache: None,
        cached: false,
        acquisition_source: crate::history::AcquisitionSource::Network,
    }
}

fn assert_fetch_output_eq(actual: &FetchOutput, expected: &FetchOutput, label: &str) {
    assert_eq!(actual.url, expected.url, "{label}: url");
    assert_eq!(actual.final_url, expected.final_url, "{label}: final_url");
    assert_eq!(
        actual.representation_url, expected.representation_url,
        "{label}: representation_url"
    );
    assert_eq!(
        actual.status_code, expected.status_code,
        "{label}: status_code"
    );
    assert_eq!(
        actual.content_type, expected.content_type,
        "{label}: content_type"
    );
    assert_eq!(actual.title, expected.title, "{label}: title");
    assert_eq!(actual.author, expected.author, "{label}: author");
    assert_eq!(
        actual.published_date, expected.published_date,
        "{label}: published_date"
    );
    assert_eq!(actual.content, expected.content, "{label}: content");
    assert_eq!(
        actual.content_bytes, expected.content_bytes,
        "{label}: content_bytes"
    );
    assert_eq!(actual.strategy, expected.strategy, "{label}: strategy");
    assert_eq!(
        actual.content_outcome, expected.content_outcome,
        "{label}: content_outcome"
    );
    assert_eq!(
        actual.acquired_sha256, expected.acquired_sha256,
        "{label}: acquired_sha256"
    );
    assert_eq!(actual.escalated, expected.escalated, "{label}: escalated");
    assert_eq!(actual.cached, expected.cached, "{label}: cached");
    assert_eq!(actual.truncated, expected.truncated, "{label}: truncated");
    assert_eq!(
        actual.next_offset, expected.next_offset,
        "{label}: next_offset"
    );
    assert_eq!(
        format!("{:?}", actual.feed_ends),
        format!("{:?}", expected.feed_ends),
        "{label}: feed_ends"
    );
    assert_eq!(
        actual.slice_origin, expected.slice_origin,
        "{label}: slice_origin"
    );
    assert_eq!(
        format!("{:?}", actual.pre_slice_sections),
        format!("{:?}", expected.pre_slice_sections),
        "{label}: pre_slice_sections"
    );
    assert_eq!(actual.warning, expected.warning, "{label}: warning");
    assert_eq!(
        actual.focus_outcome, expected.focus_outcome,
        "{label}: focus_outcome"
    );
    assert_eq!(
        actual.focus_section, expected.focus_section,
        "{label}: focus_section"
    );
    assert_eq!(
        actual.find_result, expected.find_result,
        "{label}: find_result"
    );
    assert_eq!(actual.resources, expected.resources, "{label}: resources");
    assert_eq!(actual.sections, expected.sections, "{label}: sections");
    assert_eq!(actual.ui_gates, expected.ui_gates, "{label}: ui_gates");
    assert_eq!(
        actual.evidence.is_none(),
        expected.evidence.is_none(),
        "{label}: evidence"
    );
    assert_eq!(
        actual.history_projected_text_sha256, expected.history_projected_text_sha256,
        "{label}: history_projected_text_sha256"
    );
    assert_eq!(
        actual.history_headings, expected.history_headings,
        "{label}: history_headings"
    );
}

#[tokio::test]
async fn canonical_projection_reuse_matches_fresh_projection_across_non_pdf_recipes() {
    let env = TestEnv::new();
    let ctx = env.ctx();
    let canonical = extract::CanonicalExtractOptions::canonical().to_extract_options();
    let markdown_with_footer = concat!(
        "# Plans\n\n",
        "Primary pricing details for teams.\n\n",
        "## Limits\n\n",
        "Up to 500 requests per minute.\n\n",
        "```json\n",
        "{\"@context\":\"https://schema.org\",\"@type\":\"WebPage\",\"name\":\"footer\"}\n",
        "```\n"
    );
    let html = concat!(
        "<!doctype html><html><head><title>Guide Title</title>",
        "<meta name=\"author\" content=\"Ada\"></head>",
        "<body><main><h1>Overview</h1>",
        "<p>Alpha reference with <a href=\"part.md\">relative link</a>.</p>",
        "<img src=\"arch.png\" alt=\"Architecture\">",
        "<h2>Details</h2><p>Canonical reuse preserves metadata and headings.</p>",
        "</main></body></html>"
    );
    let json =
        r#"{"name":"pleb","version":"1.0","endpoints":["/a","/b"],"nested":{"enabled":true}}"#;
    let shell_html = "<!doctype html><html><head><title>App</title></head><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";

    let cases: Vec<(&str, ProjectionRecipe, &[u8], Option<&str>)> = vec![
        (
            "html",
            ProjectionRecipe::Html {
                base_url: Some("https://example.org/docs/guide".into()),
            },
            html.as_bytes(),
            Some("text/html; charset=utf-8"),
        ),
        (
            "html_shell",
            ProjectionRecipe::Html {
                base_url: Some("https://example.org/app".into()),
            },
            shell_html.as_bytes(),
            Some("text/html; charset=utf-8"),
        ),
        (
            "structured_data_json",
            ProjectionRecipe::StructuredData {
                content_type: Some("application/json".into()),
                base_url: Some("https://example.org/api.json".into()),
            },
            json.as_bytes(),
            Some("application/json"),
        ),
        (
            "negotiated_markdown",
            ProjectionRecipe::NegotiatedMarkdown {
                base_url: Some("https://example.org/pricing".into()),
            },
            markdown_with_footer.as_bytes(),
            Some("text/markdown; charset=utf-8"),
        ),
        (
            "markdown_mirror",
            ProjectionRecipe::MarkdownMirror {
                html_final_url: "https://example.org/pricing".into(),
                mirror_url: "https://example.org/pricing.md".into(),
                is_paid_content: false,
            },
            markdown_with_footer.as_bytes(),
            Some("text/markdown; charset=utf-8"),
        ),
        (
            "raw_forge_markdown",
            ProjectionRecipe::RawForgeMarkdown {
                raw_url: "https://raw.example.org/repo/main/README.md".into(),
                logical_url: "https://example.org/repo/blob/main/README.md".into(),
            },
            b"# Repo\n\nSee [guide](docs/guide.md).\n",
            Some("text/markdown; charset=utf-8"),
        ),
        (
            "raw_forge_code",
            ProjectionRecipe::RawForgeCode {
                filename: "lib.rs".into(),
                language: Some("rust".into()),
            },
            b"pub fn answer() -> u32 { 42 }\n",
            Some("text/plain; charset=utf-8"),
        ),
        (
            "plain_text",
            ProjectionRecipe::PlainText {
                content_type: Some("text/plain; charset=utf-8".into()),
            },
            b"\xef\xbb\xbfcaf\xc3\xa9 notes\nline two\n",
            Some("text/plain; charset=utf-8"),
        ),
    ];

    for (label, recipe, bytes, mime) in cases {
        for raw_available in [false, true] {
            let mut extract = canonical.clone();
            extract.source_access = if raw_available {
                extract::SourceAccess::OriginalBytes
            } else {
                extract::SourceAccess::Formats
            };
            let case_label = format!("{label}/raw_available={raw_available}");
            let acq_check =
                make_test_acquired(recipe.clone(), bytes, mime, ContentOutcome::Complete);
            let canonical_projected = representation::project_representation_offline(
                ctx.config.pdf_worker_executable.as_deref(),
                bytes,
                &recipe,
                mime,
                &canonical,
            )
            .await
            .unwrap();
            assert!(
                can_reuse_canonical_projection(&acq_check, &canonical_projected, &extract),
                "{case_label}: expected canonical reuse"
            );
            let reused = project_acquired_to_fetch_output(
                &ctx,
                acq_check,
                Some(canonical_projected),
                &extract,
                Instant::now(),
            )
            .await
            .unwrap();
            let fresh = project_acquired_to_fetch_output(
                &ctx,
                make_test_acquired(recipe.clone(), bytes, mime, ContentOutcome::Complete),
                None,
                &extract,
                Instant::now(),
            )
            .await
            .unwrap();
            assert_fetch_output_eq(&reused, &fresh, &case_label);
        }
    }

    // Confirm reuse actually moves `canonical_projected` without re-running extraction.
    let sentinel = ProjectedRepresentation {
        document: extract::ExtractedDocument::plain(
            Some("Sentinel".into()),
            "SENTINEL_REUSED".into(),
            false,
        ),
        content_outcome: ContentOutcome::Complete,
        units_hint: ProjectionUnitsHint::Markdown,
        large_hydration_payload: false,
    };
    let html_recipe = ProjectionRecipe::Html {
        base_url: Some("https://example.org/docs/guide".into()),
    };
    let acq = make_test_acquired(
        html_recipe,
        html.as_bytes(),
        Some("text/html; charset=utf-8"),
        ContentOutcome::Complete,
    );
    assert!(can_reuse_canonical_projection(&acq, &sentinel, &canonical));
    let out =
        project_acquired_to_fetch_output(&ctx, acq, Some(sentinel), &canonical, Instant::now())
            .await
            .unwrap();
    assert_eq!(out.content, "SENTINEL_REUSED");
    assert_eq!(out.title.as_deref(), Some("Sentinel"));
}

#[tokio::test]
async fn canonical_projection_reuse_rejects_non_canonical_and_divergent_options() {
    let env = TestEnv::new();
    let ctx = env.ctx();
    let canonical = extract::CanonicalExtractOptions::canonical().to_extract_options();
    let disclosure_html = br#"<html><body><main><h1>Membership</h1><p>Open a section below.</p>
        <h3><button aria-expanded="false" aria-controls="cards">Card types</button></h3>
        <div id="cards" hidden><p>A standard card is free for residents of the harbor
        district and lasts three years. A visitor card costs 12 credits and lasts ninety
        days. Both cards work at every branch desk and at the self-service kiosks.
        Renewals are free and can be made at any desk. Standard card holders may borrow
        up to 20 items for 21 days. Visitor card holders may borrow up to 5 items for 14
        days. Reference atlases and local history folders stay in the reading room.
        Overdue items pause borrowing until they are returned. Lost cards are replaced
        at any branch desk for 2 credits.</p></div></main></body></html>"#;
    let html_recipe = ProjectionRecipe::Html {
        base_url: Some("https://example.org/membership".into()),
    };

    let sentinel = || ProjectedRepresentation {
        document: extract::ExtractedDocument::plain(
            Some("Sentinel".into()),
            "SENTINEL_MUST_NOT_BE_REUSED".into(),
            false,
        ),
        content_outcome: ContentOutcome::Complete,
        units_hint: ProjectionUnitsHint::Markdown,
        large_hydration_payload: false,
    };

    let mut non_canonical: Vec<(&str, ExtractOptions)> = Vec::new();
    macro_rules! push_case {
        ($name:expr, |$o:ident| $body:block) => {{
            let mut $o = canonical.clone();
            $body
            non_canonical.push(($name, $o));
        }};
    }
    push_case!("focus", |o| {
        o.focus = Some("visitor card".into());
    });
    push_case!("max_bytes", |o| {
        o.max_bytes = Some(48);
    });
    push_case!("outline", |o| {
        o.outline = true;
    });
    push_case!("offset", |o| {
        o.offset = 4;
    });
    push_case!("section", |o| {
        o.sections = vec!["Membership".into()];
    });
    push_case!("find", |o| {
        o.find = Some("12 credits".into());
    });
    push_case!("format_text", |o| {
        o.format = extract::OutputFormat::Text;
    });
    push_case!("scope_full", |o| {
        o.scope = extract::ExtractionScope::Full;
    });
    push_case!("no_links", |o| {
        o.include_links = false;
    });
    push_case!("no_images", |o| {
        o.include_images = false;
    });
    push_case!("max_entries", |o| {
        o.max_entries = Some(1);
    });
    push_case!("resource_kinds", |o| {
        o.resource_kinds = vec![extract::ResourceKind::Image];
    });
    push_case!("reveal_none", |o| {
        o.reveal = extract::RevealPolicy::None;
    });
    push_case!("reveal_disclosures", |o| {
        o.reveal = extract::RevealPolicy::Disclosures;
    });

    push_case!("fragment", |o| {
        o.fragment = Some(extract::FragmentTarget::PdfPage(2));
    });
    push_case!("rejected_fragment", |o| {
        o.fragment_rejected = true;
    });

    // A cap changes delivery only when the capture is an otherwise canonical PDF.
    let mut pdf = make_test_acquired(
        ProjectionRecipe::Pdf,
        b"%PDF-",
        Some("application/pdf"),
        ContentOutcome::Complete,
    );
    let mut pdf_projection = sentinel();
    let mut capped = canonical.clone();
    capped.max_bytes = Some(48);
    assert!(!can_reuse_canonical_projection(
        &pdf,
        &pdf_projection,
        &capped
    ));
    pdf_projection.units_hint = ProjectionUnitsHint::Pdf {
        pages: vec![(1, 0)],
        document_tail_start: None,
    };
    assert!(can_reuse_canonical_projection(
        &pdf,
        &pdf_projection,
        &capped
    ));
    for (label, opts) in &non_canonical {
        if opts.max_bytes.is_some() {
            continue;
        }
        let mut opts = opts.clone();
        opts.max_bytes = capped.max_bytes;
        assert!(
            !can_reuse_canonical_projection(&pdf, &pdf_projection, &opts),
            "{label}"
        );
    }
    pdf.content_outcome = ContentOutcome::IncompleteShell;
    assert!(!can_reuse_canonical_projection(
        &pdf,
        &pdf_projection,
        &capped
    ));
    pdf.content_outcome = ContentOutcome::Complete;
    pdf_projection.content_outcome = ContentOutcome::ImageOnlyDocument;
    assert!(!can_reuse_canonical_projection(
        &pdf,
        &pdf_projection,
        &capped
    ));

    for (label, opts) in non_canonical {
        let proj = sentinel();
        let acq = make_test_acquired(
            html_recipe.clone(),
            disclosure_html,
            Some("text/html; charset=utf-8"),
            ContentOutcome::Complete,
        );
        assert!(
            !can_reuse_canonical_projection(&acq, &proj, &opts),
            "{label}: must reject canonical reuse"
        );
        let with_some =
            project_acquired_to_fetch_output(&ctx, acq, Some(proj), &opts, Instant::now())
                .await
                .unwrap();
        let with_none = project_acquired_to_fetch_output(
            &ctx,
            make_test_acquired(
                html_recipe.clone(),
                disclosure_html,
                Some("text/html; charset=utf-8"),
                ContentOutcome::Complete,
            ),
            None,
            &opts,
            Instant::now(),
        )
        .await
        .unwrap();
        assert_ne!(
            with_some.content, "SENTINEL_MUST_NOT_BE_REUSED",
            "{label}: sentinel leaked"
        );
        assert_fetch_output_eq(&with_some, &with_none, label);
    }

    // `reveal = none` must actually prune disclosures that the canonical `reveal = auto` kept.
    let mut reveal_none_opts = canonical.clone();
    reveal_none_opts.reveal = extract::RevealPolicy::None;
    let real_canonical = representation::project_representation_offline(
        ctx.config.pdf_worker_executable.as_deref(),
        disclosure_html,
        &html_recipe,
        Some("text/html; charset=utf-8"),
        &canonical,
    )
    .await
    .unwrap();
    assert!(real_canonical.document.content.contains("12 credits"));
    let reveal_none_out = project_acquired_to_fetch_output(
        &ctx,
        make_test_acquired(
            html_recipe.clone(),
            disclosure_html,
            Some("text/html; charset=utf-8"),
            ContentOutcome::Complete,
        ),
        Some(real_canonical),
        &reveal_none_opts,
        Instant::now(),
    )
    .await
    .unwrap();
    assert!(!reveal_none_out.content.contains("12 credits"));

    // Incomplete acquisition must not reuse a canonical projection produced with `complete = true`.
    let incomplete_proj = sentinel();
    let incomplete_acq = make_test_acquired(
        html_recipe.clone(),
        disclosure_html,
        Some("text/html; charset=utf-8"),
        ContentOutcome::IncompleteShell,
    );
    assert!(!can_reuse_canonical_projection(
        &incomplete_acq,
        &incomplete_proj,
        &canonical
    ));
    let incomplete_some = project_acquired_to_fetch_output(
        &ctx,
        incomplete_acq,
        Some(incomplete_proj),
        &canonical,
        Instant::now(),
    )
    .await
    .unwrap();
    let incomplete_none = project_acquired_to_fetch_output(
        &ctx,
        make_test_acquired(
            html_recipe,
            disclosure_html,
            Some("text/html; charset=utf-8"),
            ContentOutcome::IncompleteShell,
        ),
        None,
        &canonical,
        Instant::now(),
    )
    .await
    .unwrap();
    assert_ne!(incomplete_some.content, "SENTINEL_MUST_NOT_BE_REUSED");
    assert_fetch_output_eq(&incomplete_some, &incomplete_none, "incomplete_acquisition");

    // Standalone SVGs with `raw_available = true` must re-project to emit the `--raw` hint.
    let mut raw_opts = canonical.clone();
    raw_opts.source_access = extract::SourceAccess::OriginalBytes;
    let ordinary = b"Vector paths omitted; pass --scope full for raw SVG XML";
    let text_recipe = ProjectionRecipe::PlainText {
        content_type: Some("text/plain".into()),
    };
    let text_canonical = representation::project_representation_offline(
        ctx.config.pdf_worker_executable.as_deref(),
        ordinary,
        &text_recipe,
        Some("text/plain"),
        &canonical,
    )
    .await
    .unwrap();
    let text_acquired = make_test_acquired(
        text_recipe,
        ordinary,
        Some("text/plain"),
        ContentOutcome::Complete,
    );
    assert!(
        can_reuse_canonical_projection(&text_acquired, &text_canonical, &raw_opts),
        "page text matching an SVG hint is still just text"
    );
    for (label, svg) in [
        ("svg_unlabeled", b"<svg><path d='M0 0'/></svg>".as_slice()),
        (
            "svg_labeled",
            b"<svg><title>Diagram</title><path d='M0 0'/></svg>".as_slice(),
        ),
    ] {
        let svg_recipe = ProjectionRecipe::PlainText {
            content_type: Some("image/svg+xml".into()),
        };
        let svg_canonical = representation::project_representation_offline(
            ctx.config.pdf_worker_executable.as_deref(),
            svg,
            &svg_recipe,
            Some("image/svg+xml"),
            &canonical,
        )
        .await
        .unwrap();
        let svg_acq = make_test_acquired(
            svg_recipe.clone(),
            svg,
            Some("image/svg+xml"),
            ContentOutcome::Complete,
        );
        assert!(
            !can_reuse_canonical_projection(&svg_acq, &svg_canonical, &raw_opts),
            "{label}: raw_available SVG must not reuse canonical projection"
        );
        let with_some = project_acquired_to_fetch_output(
            &ctx,
            svg_acq,
            Some(svg_canonical),
            &raw_opts,
            Instant::now(),
        )
        .await
        .unwrap();
        let with_none = project_acquired_to_fetch_output(
            &ctx,
            make_test_acquired(
                svg_recipe,
                svg,
                Some("image/svg+xml"),
                ContentOutcome::Complete,
            ),
            None,
            &raw_opts,
            Instant::now(),
        )
        .await
        .unwrap();
        assert!(
            with_some.content.contains("--scope full or --raw"),
            "{label}: {}",
            with_some.content
        );
        assert_fetch_output_eq(&with_some, &with_none, label);
    }
}

#[tokio::test]
async fn public_route_survives_child_defaults_and_rejects_policy_downgrade() {
    use crate::transport::{transport_error_kind, TransportErrorKind};
    let env = TestEnv::new();
    let runtime = env.ctx();
    let parent: &dyn Acquisition = &runtime;
    let scope = parent.scope(true).unwrap();
    let child: &dyn Acquisition = &scope;
    assert!(child.scope(false).is_err());
    assert!(child.scope(true).is_ok());
    assert!(child.cdp_renderer().is_none());
    assert!(!child.cef_usable());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/derived", listener.local_addr().unwrap());
    for client in [
        child.client(),
        child.robots_client(),
        child.http1_fallback_client(),
    ] {
        let client = client.unwrap();
        let error = client.get(&url).await.unwrap_err();
        assert_eq!(
            transport_error_kind(&error),
            Some(TransportErrorKind::RedirectBlocked)
        );
        let error = client
            .get_ephemeral_hop(
                &url,
                std::time::Duration::from_secs(1),
                256,
                &Default::default(),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&error),
            Some(TransportErrorKind::RedirectBlocked)
        );
    }
    let invalid = fetch_document(child, &url, &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(invalid, FetchError::InvalidInput(_)));
    // A normal request on the same runtime still uses the caller-named origin.
    // Any connection above would be accepted first and break this control.
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        let count = stream.read(&mut bytes).await.unwrap();
        assert!(bytes[..count].starts_with(b"GET /control "));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
    });
    let ordinary = parent
        .http1_fallback_client()
        .unwrap()
        .get(&url.replace("/derived", "/control"))
        .await
        .unwrap();
    assert_eq!(ordinary.body, b"ok");
    server.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn cancelling_staging_during_publication_holds_the_slot_until_rename() {
    use crate::work::test_gate::{self, Point};
    use std::sync::atomic::AtomicBool;
    use tokio::time::timeout;

    let state = TestEnv::new();
    let ctx = state.ctx();
    let slot = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = slot.clone().acquire_owned().await.unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (gate, mut entered) = test_gate::new(Point::BeforeRename);
    let bytes = vec![b'x'; 128 * 1024];
    let payload = bytes.clone();
    let task = tokio::spawn(test_gate::CURRENT.scope(
        gate,
        crate::work::scope(Arc::clone(&cancelled), permit, async move {
            let source = url::Url::parse("https://example.org/payload.txt").unwrap();
            stage_for_ctx(&ctx, &source, Some("text/plain"), payload, None).await
        }),
    ));
    let limit = Duration::from_secs(5);
    let allow = timeout(limit, entered.recv()).await.unwrap().unwrap();
    cancelled.store(true, Ordering::Release);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(slot.available_permits(), 0);
    allow.send(()).unwrap();
    let _released = timeout(limit, slot.acquire()).await.unwrap().unwrap();
    let published: Vec<_> = std::fs::read_dir(state.path().join("artifacts"))
        .unwrap()
        .map(|item| item.unwrap().path())
        .filter(|path| path.file_name().unwrap() != "CACHEDIR.TAG")
        .collect();
    assert_eq!(published.len(), 1);
    assert!(!published[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with('.'));
    assert_eq!(std::fs::read(&published[0]).unwrap(), bytes);
}

#[tokio::test]
async fn live_docs_discovery_uses_only_the_required_parses() {
    use crate::extract::html_tree::DOCUMENT_PARSES;
    let short = include_str!("../../tests/corpus/frontier_docs_hint_dom_reuse.html");
    let long = format!("{}{}", short, " ".repeat(128 * 1024));
    let rendered_bom = format!("\u{feff}{short}");
    let rewritten = format!("{short}<template shadowrootmode=open></template>");
    let url = "https://docs.example.org/guide/index.html";
    use NavigationRequest::{Hints, LinksAndHints};
    for (name, body, navigation, authenticated, classified, expected_parses, expected_hints) in [
        ("passive", short, Hints, false, false, 1, true),
        ("classified", short, Hints, false, true, 0, true),
        (
            "rendered BOM",
            rendered_bom.as_str(),
            Hints,
            false,
            true,
            1,
            true,
        ),
        ("navigation", short, LinksAndHints, false, false, 1, true),
        (
            "before rewrites",
            rewritten.as_str(),
            LinksAndHints,
            false,
            false,
            1,
            true,
        ),
        (
            "no consumer",
            short,
            NavigationRequest::None,
            false,
            true,
            0,
            false,
        ),
        ("auth", short, LinksAndHints, true, true, 0, false),
        ("long", long.as_str(), LinksAndHints, false, true, 1, true),
        (
            "long unused",
            long.as_str(),
            NavigationRequest::None,
            false,
            true,
            0,
            false,
        ),
        (
            "rewritten",
            rewritten.as_str(),
            LinksAndHints,
            false,
            true,
            1,
            true,
        ),
    ] {
        let mut page = AcquiredPage::new(
            body.as_bytes().to_vec(),
            url.into(),
            200,
            Some("text/html".into()),
            "cronet".into(),
            None,
        );
        page.body_is_utf8 = body.starts_with('\u{feff}');
        page.parsed = classified.then(|| ParsedHtml::parse(body));
        let (repr, details) = page.into_handoff(url, None).await.unwrap();
        let before = DOCUMENT_PARSES.get();
        let draft = prepare_live_projection(
            repr,
            details,
            ExtractOptions::default(),
            navigation,
            authenticated,
            false,
        )
        .unwrap();
        let parses = DOCUMENT_PARSES.get() - before;
        let has_hints = !draft.docs_index_hints.is_empty();
        assert_eq!(
            (parses, has_hints),
            (expected_parses, expected_hints),
            "{name}"
        );
    }
}

#[tokio::test]
async fn grouped_projections_parse_their_page_once() {
    use crate::extract::{html_tree::DOCUMENT_PARSES, FragmentTarget};
    let prose = "Calibrated relays keep their rating once the coil has cooled. ".repeat(30);
    let html = format!(
        "<title>Relays</title><main><h1>Relays</h1><p>{prose}</p>\
         <h2 id=errors>Errors</h2><p>Retry the relay once.</p><p>{prose}</p>\
         <h2 id=limits>Limits</h2><p>Checkpoint ravenwood allows <b id=inline>185 mA</b>.</p>\
         <table><tr><th>Part</th><th>mA</th></tr><tr id=cell><td>R1</td><td>90</td></tr></table>\
         </main>"
    );
    let markdown =
        format!("# Relays\n\n{prose}\n\n## Errors\n\nCheckpoint ravenwood.\n\n{prose}\n");
    let url = "https://docs.example.org/relays";
    let request = |anchor: Option<&str>, focus: Option<&str>, fallback: Option<&str>| {
        SharedProjectionRequest {
            url: match anchor {
                Some(anchor) => format!("{url}#{anchor}"),
                None => url.to_owned(),
            },
            extract: ExtractOptions {
                max_bytes: Some(500),
                fragment: anchor.map(|a| FragmentTarget::Anchor(a.into())),
                focus: focus.map(str::to_owned),
                ..Default::default()
            },
            fallback_focus: fallback.map(str::to_owned),
            metadata_only: false,
        }
    };
    let read = async |body: &str, mime: &str, classified: bool, requests: &[_]| {
        let mut page = AcquiredPage::new(
            body.as_bytes().to_vec(),
            url.into(),
            200,
            Some(mime.into()),
            "cronet".into(),
            None,
        );
        page.parsed = classified.then(|| ParsedHtml::parse(body));
        let (page, details) = page.into_handoff(url, None).await.unwrap();
        let before = DOCUMENT_PARSES.get();
        let source = SharedSource::Page(Box::new(details));
        let rows = project_shared_page(page, source, requests, Instant::now()).unwrap();
        let rows: Vec<_> = rows
            .iter()
            .map(|row| {
                let mut row = serde_json::to_value(row).unwrap();
                let row_fields = row.as_object_mut().unwrap();
                row_fields.remove("timing_ms").unwrap();
                row_fields.remove("url").unwrap();
                row_fields.remove("final_url").unwrap();
                row
            })
            .collect();
        (rows, DOCUMENT_PARSES.get() - before)
    };
    let focus = "ravenwood";
    for (anchors, parses, parses_when_classified) in [
        (&["errors"][..], 1, 0),
        (&["gone"], 1, 0),
        (&["errors", "limits"], 1, 0),
        (&["limits", "gone", "errors", "lost"], 1, 0),
        (&["cell", "errors"], 1, 0),
        // An anchor within a paragraph is found but gets no position. Its fallback renders again.
        (&["inline", "errors"], 1, 0),
        (&["errors", "inline"], 2, 1),
    ] {
        let requests: Vec<_> = anchors
            .iter()
            .map(|anchor| request(Some(anchor), None, Some(focus)))
            .collect();
        for (body, mime) in [(&html, "text/html"), (&markdown, "text/markdown")] {
            let is_html = mime == "text/html";
            for classified in [false, true] {
                let (rows, count) = read(body, mime, classified && is_html, &requests).await;
                let expected = match (is_html, classified) {
                    (false, _) => 0,
                    (true, false) => parses,
                    (true, true) => parses_when_classified,
                };
                assert_eq!(
                    count, expected,
                    "{anchors:?} {mime} classified={classified}"
                );
                for (anchor, row) in anchors.iter().zip(rows) {
                    let found = anchor == &"errors" || (anchor == &"limits" && is_html);
                    let alone = if found {
                        request(Some(anchor), None, None)
                    } else {
                        request(None, Some(focus), None)
                    };
                    let (alone, _) = read(body, mime, false, &[alone]).await;
                    assert_eq!(row, alone[0], "{anchors:?} {anchor} {mime}");
                    assert_eq!(row["fragment_matched"].as_str(), found.then_some(*anchor));
                }
            }
        }
    }
}
