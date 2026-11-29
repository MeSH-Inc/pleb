use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    execute_ctx_http_get, parse_http_url, resolve_target_url, sanitize_diagnostic_origin,
    sha256_hex, AcquiredPage, ContentOutcome, FetchError, FetchOptions, FetchOutput,
};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose};
use crate::context::RuntimeContext;
use crate::extract::{self, ParsedHtml};
use crate::policy::{
    classify_response_with_headers, detect_interstitial_challenge, is_markdown_content_type,
    is_mirror_acceptable_content_type, parse_markdown_link_header, parse_retry_after_secs,
    plan_strategy, BlockReason, EscalationBackend, PrimaryTransport, RawSourceCandidate,
    RawSourceKind, RenderMode, ResponseClassification, SourceMode,
};
use crate::transport::cdp::{CdpRenderOptions, CdpRenderResult, CdpRenderer};
use crate::transport::cef::{CefRenderOptions, CefRenderResult, CefRenderer};
use crate::transport::{
    is_retryable_network_error, transport_error_kind, DiagnosticHeaders, RequestHeaderOptions,
    ResponseTooLargeError, TransportErrorKind, DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
};

pub(super) async fn resolve_and_check_robots(
    ctx: &RuntimeContext,
    url: &str,
    apply_rewrites: bool,
    respect_robots: bool,
) -> std::result::Result<(url::Url, String), FetchError> {
    let parsed = parse_http_url(url)?;
    let effective = resolve_target_url(ctx, &parsed, apply_rewrites);
    let host = effective
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?
        .to_string();

    if respect_robots
        && !ctx
            .robots
            .is_allowed(ctx.robots_client(), effective.as_str())
            .await
    {
        return Err(FetchError::RobotsDisallowed {
            host,
            url: effective.to_string(),
        });
    }

    Ok((effective, host))
}

pub(super) async fn try_fetch_raw_source(
    ctx: &RuntimeContext,
    original_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
) -> std::result::Result<Option<FetchOutput>, FetchError> {
    // Spec §4.1: skip off-origin raw-source rewrites before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&candidate.raw_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    let raw_str = candidate.raw_url.as_str();
    if options.respect_robots && !ctx.robots.is_allowed(ctx.robots_client(), raw_str).await {
        return Ok(None);
    }

    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let req_opts = RequestHeaderOptions::default();
    let resp = match execute_ctx_http_get(
        ctx,
        &ctx.client,
        raw_str,
        ctx.config.timeout,
        max_bytes,
        &req_opts,
        RequestPurpose::TopLevelNavigation,
        authorized_origin,
        None,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            if ctx.is_authenticated()
                && matches!(
                    transport_error_kind(&err),
                    Some(TransportErrorKind::RedirectBlocked)
                )
            {
                return Err(map_transport_error(raw_str, err, max_bytes));
            }
            return Ok(None);
        }
    };
    if resp.status >= 400 || resp.is_html() {
        return Ok(None);
    }
    if extract::detect_binary_content(resp.content_type.as_deref(), &resp.body).is_some()
        || extract::detect_binary_content(None, &resp.body).is_some()
    {
        return Ok(None);
    }

    let body = resp.text();
    let raw_final_url =
        url::Url::parse(&resp.final_url).unwrap_or_else(|_| candidate.raw_url.clone());
    let extracted = match candidate.kind {
        RawSourceKind::Code { language }
            if !is_markdown_content_type(resp.content_type.as_deref()) =>
        {
            extract::wrap_raw_code_document(&candidate.filename, &body, language, &options.extract)
        }
        _ => match extract::extract_document_with_link_base(
            &body,
            &raw_final_url,
            effective_url,
            Some("text/markdown"),
            &options.extract,
        ) {
            Ok(doc) => doc,
            Err(_) => return Ok(None),
        },
    };

    let timing_ms = start.elapsed().as_millis() as u64;
    if let Some(host) = effective_url.host_str() {
        ctx.site_cache
            .record(host, ctx.client.transport_name(), timing_ms);
    }
    let acquired_sha256 = sha256_hex(&resp.body);
    let content_bytes = extracted.content.len();
    Ok(Some(FetchOutput {
        url: original_url.to_string(),
        final_url: resp.final_url,
        representation_url: None,
        status_code: resp.status,
        content_type: resp.content_type,
        title: extracted.title.or_else(|| Some(candidate.filename.clone())),
        content: extracted.content,
        content_bytes,
        strategy: "raw_source".to_string(),
        content_outcome: ContentOutcome::Complete,
        acquired_sha256,
        escalated: false,
        cached: false,
        truncated: extracted.truncated,
        next_offset: extracted.next_offset,
        timing_ms,
        warning: extracted.warning,
        resources: extracted.resources,
        tools: extracted.tools,
        ui_gates: extracted.ui_gates,
    }))
}

async fn fetch_validated_mirror(
    ctx: &RuntimeContext,
    mirror_url: url::Url,
    authorized_origin: Option<&CanonicalOrigin>,
    respect_robots: bool,
    max_bytes: usize,
    allow_plain_text: bool,
) -> std::result::Result<Option<(Vec<u8>, Option<String>, url::Url)>, FetchError> {
    // Spec §4.1: skip off-origin Markdown mirrors before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&mirror_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    if respect_robots
        && !ctx
            .robots
            .is_allowed(ctx.robots_client(), mirror_url.as_str())
            .await
    {
        return Ok(None);
    }
    let req_opts = RequestHeaderOptions {
        accept_markdown: true,
        ..Default::default()
    };
    let resp = match execute_ctx_http_get(
        ctx,
        &ctx.client,
        mirror_url.as_str(),
        ctx.config.timeout,
        max_bytes,
        &req_opts,
        RequestPurpose::TopLevelNavigation,
        authorized_origin,
        None,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            // Propagate authenticated policy failures distinctly from optional mirror 404s.
            if ctx.is_authenticated()
                && matches!(
                    transport_error_kind(&err),
                    Some(TransportErrorKind::RedirectBlocked | TransportErrorKind::LoadError)
                )
            {
                return Err(map_transport_error(mirror_url.as_str(), err, max_bytes));
            }
            return Ok(None);
        }
    };
    let mime_ok = if allow_plain_text {
        !resp.is_html() && is_mirror_acceptable_content_type(resp.content_type.as_deref())
    } else {
        is_markdown_content_type(resp.content_type.as_deref())
    };
    if resp.status != 200 || !mime_ok || extract::detect_binary_content(None, &resp.body).is_some()
    {
        return Ok(None);
    }
    let text = resp.text();
    if text.trim().is_empty() {
        return Ok(None);
    }
    let base = url::Url::parse(&resp.final_url).unwrap_or(mirror_url);
    Ok(Some((resp.body, resp.content_type, base)))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn try_fetch_markdown_mirror(
    ctx: &RuntimeContext,
    requested: &url::Url,
    final_url: &str,
    link_header: Option<&str>,
    html_body: &str,
    parsed_html: &mut Option<ParsedHtml>,
    source_mode: SourceMode,
    respect_robots: bool,
    max_bytes: usize,
    authorized_origin: Option<&CanonicalOrigin>,
) -> std::result::Result<Option<(Vec<u8>, Option<String>, url::Url)>, FetchError> {
    let final_url_parsed = url::Url::parse(final_url).unwrap_or_else(|_| requested.clone());

    let advertised = link_header
        .and_then(|h| parse_markdown_link_header(h, &final_url_parsed))
        .or_else(|| {
            let doc = parsed_html.get_or_insert_with(|| ParsedHtml::parse(html_body));
            doc.markdown_alternate_url(&final_url_parsed)
        });

    if let Some(mirror_url) = advertised {
        if mirror_url == final_url_parsed {
            return Ok(None);
        }
        return fetch_validated_mirror(
            ctx,
            mirror_url,
            authorized_origin,
            respect_robots,
            max_bytes,
            true,
        )
        .await;
    }

    if source_mode == SourceMode::Negotiate {
        let path = final_url_parsed.path();
        let lower_path = path.to_ascii_lowercase();
        if !path.is_empty()
            && !lower_path.ends_with('/')
            && !lower_path.ends_with(".html")
            && !lower_path.ends_with(".htm")
            && !lower_path.ends_with(".md")
        {
            let mut probe = final_url_parsed.clone();
            probe.set_path(&format!("{path}.md"));
            probe.set_fragment(None);
            return fetch_validated_mirror(
                ctx,
                probe,
                authorized_origin,
                respect_robots,
                max_bytes,
                false,
            )
            .await;
        }
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_page(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    render_mode: RenderMode,
    source_mode: SourceMode,
    wait_for_selector: Option<&str>,
    respect_robots: bool,
    capture_axtree: bool,
    reveal: crate::transport::RevealPolicy,
    scroll_steps: usize,
    authorized_origin: Option<&CanonicalOrigin>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let start = Instant::now();
    let url_str = parsed.as_str();
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?;

    let rule = ctx.rules.get(host);
    let cached = ctx.site_cache.get(host);
    let cef_available = ctx.cef.is_available();
    let cdp_renderer = ctx.cdp_renderer();
    let cdp_available = cdp_renderer.is_some();
    let effective_selector =
        wait_for_selector.or_else(|| rule.and_then(|r| r.wait_for_selector.as_deref()));

    if render_mode == RenderMode::Cef && !cef_available {
        return Err(FetchError::CefUnavailable(format!(
            "render=cef requested but pleb-renderer was not found; install CEF ({}) or use --render cdp with --cdp-url",
            crate::transport::cef::rebuild_command_hint()
        )));
    }
    if render_mode == RenderMode::Cdp {
        if ctx.config.proxy.is_some() {
            return Err(FetchError::CdpUnavailable(
                "CDP renderer cannot be used with --proxy because WebSocket CDP connections would bypass the proxy"
                    .to_string(),
            ));
        }
        if !cdp_available {
            return Err(FetchError::CdpUnavailable(
                "render=cdp requested but --cdp-url / PLEB_CDP_URL is not configured".to_string(),
            ));
        }
    }

    let plan = if ctx.is_authenticated() && render_mode != RenderMode::Cdp {
        crate::policy::StrategyPlan {
            primary: PrimaryTransport::Cronet,
            escalation: EscalationBackend::None,
            allow_cronet_fallback: false,
        }
    } else {
        plan_strategy(
            render_mode,
            rule,
            cached.as_ref(),
            cef_available,
            cdp_available,
            ctx.config.prefer_cdp,
        )
    };

    let mut fallback_used = false;
    if plan.primary == PrimaryTransport::Cdp {
        let Some(cdp) = cdp_renderer.as_deref() else {
            return Err(FetchError::CdpUnavailable(
                "CDP renderer is not configured".to_string(),
            ));
        };
        match acquire_via_cdp(
            ctx,
            cdp,
            host,
            url_str,
            effective_selector,
            capture_axtree,
            reveal,
            scroll_steps,
            start,
            false,
        )
        .await
        {
            Ok(page) => return Ok(page),
            Err(err) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                if matches!(err, FetchError::Timeout { .. }) {
                    ctx.site_cache.record(host, "cdp_timeout", timing_ms);
                }
                if is_non_fallback_cdp_fetch_error(&err) || !plan.allow_cronet_fallback {
                    return Err(err);
                }
                tracing::warn!(
                    "CDP render failed for {}: {}; falling back to network transport",
                    host,
                    err
                );
                fallback_used = true;
            }
        }
    } else if plan.primary == PrimaryTransport::Cef {
        match render_cef_checked(
            &ctx.cef,
            url_str,
            effective_selector,
            reveal,
            scroll_steps,
            ctx.config.cef_timeout,
        )
        .await
        {
            Ok(cef_res) => return classify_cef_result(ctx, host, url_str, start, cef_res, false),
            Err(err) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                if matches!(err, FetchError::Timeout { .. }) {
                    ctx.site_cache.record(host, "cef_timeout", timing_ms);
                }
                if matches!(err, FetchError::CefUnavailable(_)) || !plan.allow_cronet_fallback {
                    return Err(err);
                }
                tracing::warn!(
                    "CEF render failed for {}: {}; falling back to network transport",
                    host,
                    err
                );
                fallback_used = true;
            }
        }
    }

    let is_pdf_path = extract::url_path_ends_with_pdf(parsed.path());
    let default_max_bytes = if is_pdf_path {
        crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES
    } else {
        DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES
    };
    let max_bytes = ctx
        .config
        .max_response_bytes
        .map(|limit| {
            if is_pdf_path {
                limit.min(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES)
            } else {
                limit
            }
        })
        .unwrap_or(default_max_bytes);
    let mut effective_accept_markdown = source_mode == SourceMode::Negotiate
        || (source_mode == SourceMode::Auto && rule.is_some_and(|r| r.accept_markdown));
    let mut retried_406 = false;
    let mut retried_429 = false;
    let mut retried_network = false;
    let mut used_http1_fallback = false;
    let mut network_strategy = ctx.client.transport_name();
    let mut current_url = url_str.to_string();
    let mut visited_refresh = std::collections::HashSet::from([current_url.clone()]);
    let http_deadline = Instant::now() + ctx.config.timeout;
    let (
        status,
        final_url,
        content_type,
        link_header,
        diagnostics,
        is_html,
        raw_body,
        body,
        mut parsed_html,
    ) = {
        const MAX_META_REFRESH_HOPS: usize = 3;
        let mut hop = 0usize;
        loop {
            let req_opts = RequestHeaderOptions {
                accept_markdown: effective_accept_markdown,
                ..Default::default()
            };
            let primary_res = if used_http1_fallback {
                let remaining = http_deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1));
                let h1_client = ctx.http1_fallback_client().map_err(FetchError::Transport)?;
                execute_ctx_http_get(
                    ctx,
                    &h1_client,
                    &current_url,
                    remaining,
                    max_bytes,
                    &req_opts,
                    RequestPurpose::TopLevelNavigation,
                    authorized_origin,
                    None,
                )
                .await
            } else {
                execute_ctx_http_get(
                    ctx,
                    &ctx.client,
                    &current_url,
                    ctx.config.timeout,
                    max_bytes,
                    &req_opts,
                    RequestPurpose::TopLevelNavigation,
                    authorized_origin,
                    None,
                )
                .await
            };
            let resp = match primary_res {
                Ok(resp) => resp,
                Err(primary_err) => {
                    let remaining = http_deadline.saturating_duration_since(Instant::now());
                    if !retried_network
                        && is_retryable_network_error(&primary_err)
                        && remaining >= Duration::from_millis(250)
                    {
                        retried_network = true;
                        if ctx.is_authenticated() {
                            tracing::debug!(
                                origin = %sanitize_diagnostic_origin(&current_url),
                                kind = ?transport_error_kind(&primary_err),
                                "authenticated primary transport failed; trying ephemeral HTTP/1.1 fallback"
                            );
                        } else {
                            tracing::debug!(
                                url = %current_url,
                                error = %primary_err,
                                "primary transport failed with retryable network error; trying HTTP/1.1 fallback"
                            );
                        }
                        let h1_res = match ctx.http1_fallback_client() {
                            Ok(h1_client) => execute_ctx_http_get(
                                ctx,
                                &h1_client,
                                &current_url,
                                remaining,
                                max_bytes,
                                &req_opts,
                                RequestPurpose::TopLevelNavigation,
                                authorized_origin,
                                None,
                            )
                            .await
                            .map(|resp| (h1_client.transport_name(), resp)),
                            Err(err) => Err(err),
                        };
                        match h1_res {
                            Ok((h1_strategy, h1_resp)) => {
                                if cfg!(feature = "cronet")
                                    && plan.escalation == EscalationBackend::None
                                    && matches!(h1_resp.status, 403 | 429 | 503)
                                {
                                    return Err(map_transport_error(
                                        &current_url,
                                        primary_err,
                                        max_bytes,
                                    ));
                                }
                                fallback_used = true;
                                used_http1_fallback = true;
                                network_strategy = h1_strategy;
                                h1_resp
                            }
                            Err(h1_err) => {
                                if ctx.is_authenticated() {
                                    tracing::debug!(
                                        origin = %sanitize_diagnostic_origin(&current_url),
                                        kind = ?transport_error_kind(&h1_err),
                                        "authenticated HTTP/1.1 fallback failed"
                                    );
                                } else {
                                    tracing::debug!(
                                        url = %current_url,
                                        error = %h1_err,
                                        "HTTP/1.1 fallback failed after primary network error"
                                    );
                                }
                                if let Some(escalated) = try_network_error_browser_escalation(
                                    ctx,
                                    plan.escalation,
                                    cdp_renderer.as_deref(),
                                    host,
                                    start,
                                    &current_url,
                                    effective_selector,
                                    capture_axtree,
                                )
                                .await
                                {
                                    return escalated;
                                }
                                return Err(map_transport_error(
                                    &current_url,
                                    primary_err,
                                    max_bytes,
                                ));
                            }
                        }
                    } else {
                        return Err(map_transport_error(&current_url, primary_err, max_bytes));
                    }
                }
            };
            let status = resp.status;
            let final_url = resp.final_url.clone();
            let mut content_type = resp.content_type.clone();
            let link_header = resp.link_header.clone();
            let diagnostics = resp.diagnostics.clone();
            let declared_html = matches!(
                extract::extract_mime(content_type.as_deref()).as_deref(),
                Some("text/html" | "application/xhtml+xml")
            );
            let sniffed_html = extract::has_positive_html_prefix(&resp.body);
            let mut is_html = resp.is_html() || sniffed_html;

            if status == 406 && effective_accept_markdown && !retried_406 {
                effective_accept_markdown = false;
                retried_406 = true;
                continue;
            }
            if status == 429 && !retried_429 {
                if let Some(secs) = parse_retry_after_secs(diagnostics.retry_after.as_deref()) {
                    if secs <= 5 {
                        let wait = if secs == 0 {
                            Duration::from_millis(50)
                        } else {
                            Duration::from_secs(secs)
                        };
                        if http_deadline.saturating_duration_since(Instant::now()) > wait {
                            tokio::time::sleep(wait).await;
                            retried_429 = true;
                            continue;
                        }
                    }
                }
            }

            if status < 400 {
                if sniffed_html && !declared_html {
                    is_html = true;
                    content_type = Some("text/html; charset=utf-8".to_string());
                } else {
                    let final_path = url::Url::parse(&final_url)
                        .map(|u| u.path().to_string())
                        .unwrap_or_else(|_| parsed.path().to_string());
                    if extract::is_verified_pdf_payload(
                        content_type.as_deref(),
                        &final_path,
                        &resp.body,
                    ) {
                        ctx.site_cache.record(
                            host,
                            network_strategy,
                            start.elapsed().as_millis() as u64,
                        );
                        return Ok(AcquiredPage {
                            body: resp.body,
                            final_url,
                            extract_base_url: None,
                            status_code: status,
                            content_type: Some("application/pdf".to_string()),
                            strategy: network_strategy.to_string(),
                            content_outcome: ContentOutcome::Complete,
                            escalated: fallback_used,
                            cached: false,
                            warning: None,
                            parsed: None,
                            axtree_text: None,
                            imperative_tools: Vec::new(),
                            capture_meta: Default::default(),
                        });
                    }
                    if let Some(detected_mime) =
                        extract::detect_binary_content(content_type.as_deref(), &resp.body)
                    {
                        return Err(FetchError::UnsupportedContentType {
                            url: final_url,
                            content_type: detected_mime.or(content_type),
                            byte_count: resp.body.len(),
                            reason: super::UnsupportedContentReason::BinaryPayload,
                        });
                    }
                }
            }

            let body = resp.text();
            let raw_body = resp.body;
            let mut parsed_html = None;
            if status == 200
                && is_html
                && hop < MAX_META_REFRESH_HOPS
                && extract::dom::may_contain_meta_refresh(&body)
            {
                let page_url = url::Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
                let refresh_target = parsed_html
                    .get_or_insert_with(|| ParsedHtml::parse(&body))
                    .meta_refresh_url(&page_url);
                if let Some(next_url) = refresh_target {
                    if let Some(auth_origin) = authorized_origin {
                        if auth_origin.scheme() == "https" && next_url.scheme() != "https" {
                            return Err(FetchError::Transport(anyhow::Error::new(
                                crate::transport::TransportError::new(
                                    TransportErrorKind::RedirectBlocked,
                                    "blocked https-to-http meta-refresh downgrade",
                                ),
                            )));
                        }
                        if CanonicalOrigin::from_url(&next_url).ok().as_ref() != Some(auth_origin) {
                            break (
                                status,
                                final_url,
                                content_type,
                                link_header,
                                diagnostics,
                                is_html,
                                raw_body,
                                body,
                                parsed_html,
                            );
                        }
                    }
                    let next_str = next_url.to_string();
                    if visited_refresh.insert(next_str.clone()) {
                        if respect_robots
                            && !ctx.robots.is_allowed(ctx.robots_client(), &next_str).await
                        {
                            return Err(FetchError::RobotsDisallowed {
                                host: next_url.host_str().unwrap_or(host).to_string(),
                                url: next_str,
                            });
                        }
                        current_url = next_str;
                        hop += 1;
                        continue;
                    }
                }
            }

            break (
                status,
                final_url,
                content_type,
                link_header,
                diagnostics,
                is_html,
                raw_body,
                body,
                parsed_html,
            );
        }
    };
    let classification = classify_response_with_headers(
        status,
        is_html,
        Some(url_str),
        Some(&final_url),
        &body,
        &diagnostics,
        &mut parsed_html,
    );

    let record_network_page = |body: Vec<u8>,
                               final_url,
                               extract_base_url,
                               content_type,
                               strategy: &str,
                               parsed|
     -> AcquiredPage {
        ctx.site_cache
            .record(host, network_strategy, start.elapsed().as_millis() as u64);
        AcquiredPage {
            body,
            final_url,
            extract_base_url,
            status_code: status,
            content_type,
            strategy: strategy.to_string(),
            content_outcome: ContentOutcome::Complete,
            escalated: fallback_used,
            cached: false,
            warning: None,
            parsed,
            axtree_text: None,
            imperative_tools: Vec::new(),
            capture_meta: Default::default(),
        }
    };

    match classification {
        ResponseClassification::Ok => {
            if effective_accept_markdown
                && status < 400
                && is_markdown_content_type(content_type.as_deref())
            {
                return Ok(record_network_page(
                    raw_body,
                    final_url,
                    None,
                    content_type,
                    "markdown_negotiated",
                    None,
                ));
            }

            if source_mode != SourceMode::None && status == 200 && is_html {
                if let Some((mirror_body, mirror_content_type, mirror_base_url)) =
                    try_fetch_markdown_mirror(
                        ctx,
                        parsed,
                        &final_url,
                        link_header.as_deref(),
                        &body,
                        &mut parsed_html,
                        source_mode,
                        respect_robots,
                        max_bytes,
                        authorized_origin,
                    )
                    .await?
                {
                    return Ok(record_network_page(
                        mirror_body,
                        final_url,
                        Some(mirror_base_url),
                        mirror_content_type.or_else(|| Some("text/markdown".to_string())),
                        "markdown_mirror",
                        None,
                    ));
                }
            }

            Ok(record_network_page(
                raw_body,
                final_url,
                None,
                content_type,
                network_strategy,
                parsed_html,
            ))
        }
        ResponseClassification::JavaScriptShell { reason } => {
            let mut escalation_failure: Option<(&'static str, String)> = None;
            match plan.escalation {
                EscalationBackend::Cef => {
                    match try_cef_escalation(ctx, host, start, &final_url, effective_selector).await
                    {
                        RendererEscalation::Completed(res) => return *res,
                        RendererEscalation::Unavailable(err) => return Err(err),
                        RendererEscalation::RenderFailed(err) => {
                            tracing::warn!(
                                "JS shell detected ({}) on {} and CEF escalation failed: {}",
                                reason,
                                host,
                                err
                            );
                            escalation_failure = Some(("CEF", err.to_string()));
                        }
                    }
                }
                EscalationBackend::Cdp => {
                    if let Some(cdp) = cdp_renderer.as_deref() {
                        match try_cdp_escalation(
                            ctx,
                            cdp,
                            host,
                            start,
                            &final_url,
                            effective_selector,
                            capture_axtree,
                        )
                        .await
                        {
                            RendererEscalation::Completed(res) => return *res,
                            RendererEscalation::Unavailable(err) => return Err(err),
                            RendererEscalation::RenderFailed(err) => {
                                if is_non_fallback_cdp_fetch_error(&err) {
                                    return Err(err);
                                }
                                tracing::warn!(
                                    "JS shell detected ({}) on {} and CDP escalation failed: {}",
                                    reason,
                                    host,
                                    err
                                );
                                escalation_failure = Some(("CDP", err.to_string()));
                            }
                        }
                    }
                }
                EscalationBackend::None => {}
            }
            let warning = Some(match escalation_failure {
                Some((backend, err)) => format!(
                    "JavaScript shell detected ({reason}) and {backend} escalation failed ({err}); returning unrendered HTML"
                ),
                None if render_mode == RenderMode::Cronet => format!(
                    "JavaScript shell detected ({reason}) but --render cronet disabled browser escalation; returning unrendered HTML"
                ),
                None if !cef_available && !cdp_available => format!(
                    "JavaScript shell detected ({reason}) but no browser renderer (CEF or CDP) is available; install CEF ({}) or pass --cdp-url",
                    crate::transport::cef::rebuild_command_hint()
                ),
                None => format!(
                    "JavaScript shell detected ({reason}) and browser escalation was skipped; returning unrendered HTML"
                ),
            });
            Ok(AcquiredPage {
                body: raw_body,
                final_url,
                extract_base_url: None,
                status_code: status,
                content_type,
                strategy: network_strategy.to_string(),
                content_outcome: ContentOutcome::IncompleteShell,
                escalated: fallback_used,
                cached: false,
                warning,
                parsed: parsed_html,
                axtree_text: None,
                imperative_tools: Vec::new(),
                capture_meta: Default::default(),
            })
        }
        ResponseClassification::Blocked { status, reason } => {
            match plan.escalation {
                EscalationBackend::Cef => {
                    match try_cef_escalation(ctx, host, start, &final_url, effective_selector).await
                    {
                        RendererEscalation::Completed(res) => return *res,
                        RendererEscalation::Unavailable(err) => return Err(err),
                        RendererEscalation::RenderFailed(err) => {
                            return Err(FetchError::Blocked {
                                url: final_url,
                                status,
                                reason,
                                detail: format_block_detail(
                                    &format!("network blocked and CEF escalation failed: {}", err),
                                    &diagnostics,
                                ),
                            });
                        }
                    }
                }
                EscalationBackend::Cdp => {
                    if let Some(cdp) = cdp_renderer.as_deref() {
                        match try_cdp_escalation(
                            ctx,
                            cdp,
                            host,
                            start,
                            &final_url,
                            effective_selector,
                            capture_axtree,
                        )
                        .await
                        {
                            RendererEscalation::Completed(res) => return *res,
                            RendererEscalation::Unavailable(err) => return Err(err),
                            RendererEscalation::RenderFailed(err) => {
                                if matches!(
                                    err,
                                    FetchError::Challenge { .. } | FetchError::HttpError { .. }
                                ) {
                                    return Err(err);
                                }
                                return Err(FetchError::Blocked {
                                    url: final_url,
                                    status,
                                    reason,
                                    detail: format_block_detail(
                                        &format!(
                                            "network blocked and CDP escalation failed: {}",
                                            err
                                        ),
                                        &diagnostics,
                                    ),
                                });
                            }
                        }
                    }
                }
                EscalationBackend::None => {}
            }
            let base = if !cef_available && !cdp_available && render_mode != RenderMode::Cronet {
                format!(
                    "site blocked the request and no browser renderer (CEF or CDP) is available; install CEF ({}) or pass --cdp-url",
                    crate::transport::cef::rebuild_command_hint()
                )
            } else {
                "site blocked the request".to_string()
            };
            Err(FetchError::Blocked {
                url: final_url,
                status,
                reason,
                detail: format_block_detail(&base, &diagnostics),
            })
        }
        ResponseClassification::RateLimited {
            status,
            retry_after_secs,
        } => {
            let base = match retry_after_secs {
                Some(secs) => format!("rate limited by origin (Retry-After: {secs}s)"),
                None => "rate limited by origin".to_string(),
            };
            Err(FetchError::Blocked {
                url: final_url,
                status,
                reason: BlockReason::RateLimited,
                detail: format_block_detail(&base, &diagnostics),
            })
        }
        ResponseClassification::Challenge { status, reason } => Err(FetchError::Challenge {
            url: final_url,
            status,
            reason,
        }),
        ResponseClassification::HttpError { status } => Err(FetchError::HttpError {
            url: final_url,
            status,
        }),
    }
}

enum RendererEscalation {
    Completed(Box<std::result::Result<AcquiredPage, FetchError>>),
    Unavailable(FetchError),
    RenderFailed(FetchError),
}

#[allow(clippy::too_many_arguments)]
async fn try_network_error_browser_escalation(
    ctx: &RuntimeContext,
    escalation: EscalationBackend,
    cdp_renderer: Option<&CdpRenderer>,
    host: &str,
    start: Instant,
    url: &str,
    wait_for_selector: Option<&str>,
    capture_axtree: bool,
) -> Option<std::result::Result<AcquiredPage, FetchError>> {
    let (backend, outcome) = match escalation {
        EscalationBackend::Cef => (
            "CEF",
            try_cef_escalation(ctx, host, start, url, wait_for_selector).await,
        ),
        EscalationBackend::Cdp => {
            let cdp = cdp_renderer?;
            (
                "CDP",
                try_cdp_escalation(
                    ctx,
                    cdp,
                    host,
                    start,
                    url,
                    wait_for_selector,
                    capture_axtree,
                )
                .await,
            )
        }
        EscalationBackend::None => return None,
    };
    match outcome {
        RendererEscalation::Completed(res) => Some(*res),
        RendererEscalation::RenderFailed(err)
            if matches!(
                err,
                FetchError::Challenge { .. } | FetchError::HttpError { .. }
            ) =>
        {
            Some(Err(err))
        }
        RendererEscalation::Unavailable(err) | RendererEscalation::RenderFailed(err) => {
            tracing::warn!(
                "network error on {} and {} escalation failed: {}",
                host,
                backend,
                err
            );
            None
        }
    }
}

async fn try_cef_escalation(
    ctx: &RuntimeContext,
    host: &str,
    start: Instant,
    url: &str,
    wait_for_selector: Option<&str>,
) -> RendererEscalation {
    match render_cef_checked(
        &ctx.cef,
        url,
        wait_for_selector,
        crate::transport::RevealPolicy::None,
        0,
        ctx.config.cef_timeout,
    )
    .await
    {
        Ok(cef_res) => RendererEscalation::Completed(Box::new(classify_cef_result(
            ctx, host, url, start, cef_res, true,
        ))),
        Err(err @ FetchError::CefUnavailable(_)) => RendererEscalation::Unavailable(err),
        Err(err) => RendererEscalation::RenderFailed(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_cdp_escalation(
    ctx: &RuntimeContext,
    cdp: &CdpRenderer,
    host: &str,
    start: Instant,
    url: &str,
    wait_for_selector: Option<&str>,
    capture_axtree: bool,
) -> RendererEscalation {
    match acquire_via_cdp(
        ctx,
        cdp,
        host,
        url,
        wait_for_selector,
        capture_axtree,
        crate::transport::RevealPolicy::None,
        0,
        start,
        true,
    )
    .await
    {
        Ok(page) => RendererEscalation::Completed(Box::new(Ok(page))),
        Err(err @ FetchError::CdpUnavailable(_)) => RendererEscalation::Unavailable(err),
        Err(err) => {
            if matches!(err, FetchError::Timeout { .. }) {
                ctx.site_cache
                    .record(host, "cdp_timeout", start.elapsed().as_millis() as u64);
            }
            RendererEscalation::RenderFailed(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_via_cdp(
    ctx: &RuntimeContext,
    cdp: &CdpRenderer,
    host: &str,
    url: &str,
    wait_for_selector: Option<&str>,
    capture_axtree: bool,
    reveal: crate::transport::RevealPolicy,
    scroll_steps: usize,
    start: Instant,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let auth_seed = if let Some(session) = ctx.auth_session() {
        let parsed = url::Url::parse(url).map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
        let jar = session
            .jar
            .lock()
            .map_err(|_| FetchError::Transport(anyhow::anyhow!("cookie jar lock poisoned")))?;
        let authorized_origin = jar
            .pin()
            .validate_target_url(&parsed)
            .map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
        let now = crate::auth::storage_state::now_unix_secs();
        jar.ensure_usable_for_cdp(&authorized_origin, now)
            .map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
        let local_storage = jar
            .local_storage_for(&authorized_origin)
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        (
                            e.name.clone(),
                            crate::auth::SecretString::new(e.value.as_str()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Arc::new(crate::transport::cdp::CdpAuthSeed {
            pin: jar.pin().clone(),
            cookies: jar.cdp_cookies_for_origin(&authorized_origin, now),
            authorized_origin,
            local_storage,
        }))
    } else {
        None
    };
    let allow_local_targets = auth_seed
        .as_deref()
        .is_some_and(|seed| seed.pin.is_localhost());
    let opts = CdpRenderOptions {
        wait_for_selector: wait_for_selector.map(|s| s.to_string()),
        capture_axtree,
        max_response_bytes: max_bytes,
        allow_local_targets,
        reveal,
        scroll_steps,
        auth_seed,
    };
    let res = cdp
        .render(url, &opts, ctx.config.cdp_timeout)
        .await
        .map_err(|err| map_cdp_error(url, err, max_bytes))?;
    if let Some(reason) = detect_interstitial_challenge(&res.html) {
        return Err(challenge_error_from_cdp(res, reason));
    }
    classify_cdp_result(ctx, host, url, start, res, escalated)
}

#[allow(clippy::too_many_arguments)]
fn classify_rendered_result(
    ctx: &RuntimeContext,
    host: &str,
    requested_url: &str,
    start: Instant,
    strategy: &'static str,
    final_url: String,
    status_code: u16,
    html: String,
    content_type: Option<String>,
    axtree_text: Option<String>,
    imperative_tools: Vec<crate::extract::WebMcpToolDescriptor>,
    capture_meta: crate::transport::BrowserCaptureMetadata,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    if status_code == 0 {
        return Err(FetchError::Transport(anyhow::anyhow!(
            "{} render did not capture an HTTP status code for {final_url}",
            strategy.to_ascii_uppercase()
        )));
    }

    let mut parsed_html = None;
    let empty_headers = DiagnosticHeaders::default();
    match classify_response_with_headers(
        status_code,
        true,
        Some(requested_url),
        Some(&final_url),
        &html,
        &empty_headers,
        &mut parsed_html,
    ) {
        ResponseClassification::Ok => {
            let timing_ms = start.elapsed().as_millis() as u64;
            ctx.site_cache.record(host, strategy, timing_ms);
            Ok(AcquiredPage {
                body: html.into_bytes(),
                final_url,
                extract_base_url: None,
                status_code,
                content_type,
                strategy: strategy.to_string(),
                content_outcome: ContentOutcome::Complete,
                escalated,
                cached: false,
                warning: None,
                parsed: parsed_html,
                axtree_text,
                imperative_tools,
                capture_meta,
            })
        }
        ResponseClassification::JavaScriptShell { reason } => Ok(AcquiredPage {
            body: html.into_bytes(),
            final_url,
            extract_base_url: None,
            status_code,
            content_type,
            strategy: strategy.to_string(),
            content_outcome: ContentOutcome::IncompleteShell,
            escalated,
            cached: false,
            warning: Some(format!(
                "JavaScript shell remained unhydrated after {} render ({reason}); returning partial rendered HTML",
                strategy.to_ascii_uppercase()
            )),
            parsed: parsed_html,
            axtree_text,
            imperative_tools,
            capture_meta,
        }),
        ResponseClassification::Blocked { status, reason } => Err(FetchError::Blocked {
            url: final_url,
            status,
            reason,
            detail: format_block_detail(
                &format!(
                    "site blocked the request after {} render",
                    strategy.to_ascii_uppercase()
                ),
                &empty_headers,
            ),
        }),
        ResponseClassification::RateLimited {
            status,
            retry_after_secs,
        } => Err(FetchError::Blocked {
            url: final_url,
            status,
            reason: BlockReason::RateLimited,
            detail: format_block_detail(
                &match retry_after_secs {
                    Some(secs) => format!(
                        "rate limited after {} render (Retry-After: {secs}s)",
                        strategy.to_ascii_uppercase()
                    ),
                    None => format!("rate limited after {} render", strategy.to_ascii_uppercase()),
                },
                &empty_headers,
            ),
        }),
        ResponseClassification::Challenge { status, reason } => Err(FetchError::Challenge {
            url: final_url,
            status,
            reason,
        }),
        ResponseClassification::HttpError { status } => Err(FetchError::HttpError {
            url: final_url,
            status,
        }),
    }
}

fn format_block_detail(base: &str, diagnostics: &DiagnosticHeaders) -> String {
    let mut detail = base.to_string();
    if let Some(summary) = diagnostics.summary() {
        detail.push_str(&format!(" [{summary}]"));
    }
    if !cfg!(feature = "cronet") {
        detail.push_str(
            "; built without Cronet Chrome TLS (rebuild with --features cronet for Chrome TLS/HTTP2/QUIC)",
        );
    }
    detail
}

pub(super) fn classify_cdp_attach_result(
    expected_origin: Option<&str>,
    res: CdpRenderResult,
) -> std::result::Result<AcquiredPage, FetchError> {
    if let Some(reason) = detect_interstitial_challenge(&res.html) {
        return Err(FetchError::Challenge {
            url: res.final_url,
            status: 0,
            reason,
        });
    }
    let content_type = res
        .content_type
        .filter(|c| extract::is_html_content_type(Some(c)))
        .or_else(|| Some("text/html".to_string()));
    let mut parsed_html = None;
    let empty_headers = DiagnosticHeaders::default();
    match classify_response_with_headers(
        200,
        true,
        expected_origin,
        Some(&res.final_url),
        &res.html,
        &empty_headers,
        &mut parsed_html,
    ) {
        ResponseClassification::Ok => Ok(AcquiredPage {
            body: res.html.into_bytes(),
            final_url: res.final_url,
            extract_base_url: None,
            status_code: 0,
            content_type,
            strategy: "cdp_attach".to_string(),
            content_outcome: ContentOutcome::Complete,
            escalated: false,
            cached: false,
            warning: None,
            parsed: parsed_html,
            axtree_text: res.axtree_text,
            imperative_tools: res.imperative_tools,
            capture_meta: Default::default(),
        }),
        ResponseClassification::JavaScriptShell { reason } => Ok(AcquiredPage {
            body: res.html.into_bytes(),
            final_url: res.final_url,
            extract_base_url: None,
            status_code: 0,
            content_type,
            strategy: "cdp_attach".to_string(),
            content_outcome: ContentOutcome::IncompleteShell,
            escalated: false,
            cached: false,
            warning: Some(format!(
                "JavaScript shell remained unhydrated in attached CDP page ({reason}); returning partial HTML"
            )),
            parsed: parsed_html,
            axtree_text: res.axtree_text,
            imperative_tools: res.imperative_tools,
            capture_meta: Default::default(),
        }),
        ResponseClassification::Blocked { reason, .. } => Err(FetchError::Blocked {
            url: res.final_url,
            status: 0,
            reason,
            detail: format_block_detail("attached CDP page blocked", &empty_headers),
        }),
        ResponseClassification::RateLimited {
            retry_after_secs, ..
        } => Err(FetchError::Blocked {
            url: res.final_url,
            status: 0,
            reason: BlockReason::RateLimited,
            detail: format_block_detail(
                &match retry_after_secs {
                    Some(secs) => format!("rate limited in attached CDP page (Retry-After: {secs}s)"),
                    None => "rate limited in attached CDP page".to_string(),
                },
                &empty_headers,
            ),
        }),
        ResponseClassification::Challenge { reason, .. } => Err(FetchError::Challenge {
            url: res.final_url,
            status: 0,
            reason,
        }),
        ResponseClassification::HttpError { status } => Err(FetchError::HttpError {
            url: res.final_url,
            status,
        }),
    }
}

fn classify_cdp_result(
    ctx: &RuntimeContext,
    host: &str,
    requested_url: &str,
    start: Instant,
    res: CdpRenderResult,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    let content_type = res
        .content_type
        .filter(|c| extract::is_html_content_type(Some(c)))
        .or_else(|| Some("text/html".to_string()));
    classify_rendered_result(
        ctx,
        host,
        requested_url,
        start,
        "cdp",
        res.final_url,
        res.status_code,
        res.html,
        content_type,
        res.axtree_text,
        res.imperative_tools,
        res.capture_meta,
        escalated,
    )
}

fn challenge_error_from_cdp(result: CdpRenderResult, reason: String) -> FetchError {
    let status = if result.status_code != 0 {
        result.status_code
    } else {
        403
    };
    FetchError::Challenge {
        url: result.final_url,
        status,
        reason,
    }
}

fn is_non_fallback_cdp_fetch_error(err: &FetchError) -> bool {
    match err {
        FetchError::CdpUnavailable(_)
        | FetchError::Challenge { .. }
        | FetchError::Blocked { .. }
        | FetchError::HttpError { .. }
        | FetchError::ResponseTooLarge { .. } => true,
        FetchError::Transport(inner) => matches!(
            transport_error_kind(inner),
            Some(TransportErrorKind::InvalidSelector | TransportErrorKind::RedirectBlocked)
        ),
        _ => false,
    }
}

fn classify_cef_result(
    ctx: &RuntimeContext,
    host: &str,
    requested_url: &str,
    start: Instant,
    res: CefRenderResult,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    classify_rendered_result(
        ctx,
        host,
        requested_url,
        start,
        "cef",
        res.final_url,
        res.status_code,
        res.html,
        Some("text/html".to_string()),
        None,
        Vec::new(),
        res.capture_meta,
        escalated,
    )
}

async fn render_cef_checked(
    cef: &CefRenderer,
    url: &str,
    wait_for_selector: Option<&str>,
    reveal: crate::transport::RevealPolicy,
    scroll_steps: usize,
    timeout: Duration,
) -> std::result::Result<CefRenderResult, FetchError> {
    let deadline = Instant::now() + timeout;
    let opts = CefRenderOptions {
        wait_for_selector: wait_for_selector.map(|s| s.to_string()),
        reveal,
        scroll_steps,
    };

    let first_attempt = cef.render(url, &opts, timeout).await;
    let result = match first_attempt {
        Ok(first) => {
            if let Some(reason) = detect_interstitial_challenge(&first.html) {
                return Err(challenge_error_from_cef(first, reason));
            }
            if is_acceptable_cef_render(&first) {
                first
            } else {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining > Duration::from_secs(2) {
                    cef.render(url, &opts, remaining)
                        .await
                        .map_err(|err| map_cef_error(url, err))?
                } else {
                    first
                }
            }
        }
        Err(err) => {
            if is_non_retryable_cef_error(&err) {
                return Err(map_cef_error(url, err));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining > Duration::from_secs(2) {
                cef.render(url, &opts, remaining)
                    .await
                    .map_err(|retry_err| map_cef_error(url, retry_err))?
            } else {
                return Err(map_cef_error(url, err));
            }
        }
    };

    if let Some(reason) = detect_interstitial_challenge(&result.html) {
        return Err(challenge_error_from_cef(result, reason));
    }

    Ok(result)
}

fn challenge_error_from_cef(result: CefRenderResult, reason: String) -> FetchError {
    let status = if result.status_code != 0 {
        result.status_code
    } else {
        403
    };
    FetchError::Challenge {
        url: result.final_url,
        status,
        reason,
    }
}

pub(super) fn is_non_retryable_cef_error(err: &anyhow::Error) -> bool {
    matches!(
        transport_error_kind(err),
        Some(
            TransportErrorKind::Timeout
                | TransportErrorKind::ProtocolMismatch
                | TransportErrorKind::InvalidSelector
                | TransportErrorKind::Canceled
                | TransportErrorKind::ResponseTooLarge
                | TransportErrorKind::RedirectBlocked
        )
    )
}

fn map_backend_error(
    url: &str,
    err: anyhow::Error,
    max_response_bytes: usize,
    on_protocol_mismatch: fn(String) -> FetchError,
) -> FetchError {
    if let Some(too_large) = err.downcast_ref::<ResponseTooLargeError>() {
        return FetchError::ResponseTooLarge {
            url: url.to_string(),
            limit_bytes: too_large.limit_bytes,
        };
    }
    match transport_error_kind(&err) {
        Some(TransportErrorKind::Timeout) => FetchError::Timeout {
            url: url.to_string(),
            detail: err.to_string(),
        },
        Some(TransportErrorKind::ResponseTooLarge) => FetchError::ResponseTooLarge {
            url: url.to_string(),
            limit_bytes: max_response_bytes,
        },
        Some(TransportErrorKind::ProtocolMismatch) => on_protocol_mismatch(err.to_string()),
        _ => FetchError::Transport(err),
    }
}

pub(super) fn map_transport_error(
    url: &str,
    err: anyhow::Error,
    max_response_bytes: usize,
) -> FetchError {
    map_backend_error(url, err, max_response_bytes, FetchError::CefUnavailable)
}

fn map_cef_error(url: &str, err: anyhow::Error) -> FetchError {
    map_transport_error(url, err, DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES)
}

pub(super) fn map_cdp_error(
    url: &str,
    err: anyhow::Error,
    max_response_bytes: usize,
) -> FetchError {
    map_backend_error(url, err, max_response_bytes, FetchError::CdpUnavailable)
}

fn is_acceptable_cef_render(res: &CefRenderResult) -> bool {
    !res.html.trim().is_empty() && res.status_code != 0
}
