mod cache;
mod escalation;
#[cfg(test)]
mod evidence_tests;
mod source;

pub(super) use escalation::{
    classify_cdp_attach_result, classify_cef_result, map_cdp_error, map_transport_error,
};
#[cfg(test)]
pub(super) use escalation::{is_non_retryable_cef_error, map_cef_error};
pub(super) use source::{acquire_raw_source, try_fetch_feed_rewrite, try_fetch_raw_source};

use cache::{
    cache_navigation, cached_entry_to_acquired_page, can_admit_final_urls, check_cached_robots,
    effective_accept_class, html_covers_markdown, maybe_store_daemon_digest,
    page_cache_phase_a_eligible, page_cache_url_allowed, revalidate_cached_page,
    try_daemon_digest_lookup,
};
use escalation::{
    acquire_via_cdp, format_block_detail, is_non_fallback_render_error, render_cef_checked,
    try_cdp_escalation, try_cef_escalation, try_network_error_browser_escalation,
    RendererEscalation,
};
use source::try_fetch_markdown_mirror;

use std::time::{Duration, Instant};

use super::representation::require_public_capture_evidence;
use super::{
    execute_ctx_http_get, parse_http_url, resolve_target_url, sanitize_diagnostic_origin,
    sha256_hex, verify_acquired_digest, AcquiredPage, ContentOutcome, FetchError,
    PendingPdfCacheCommit,
};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose};
use crate::calendar::now_unix_secs;
use crate::context::RuntimeContext;
use crate::extract::{self, ParsedHtml};
use crate::http_evidence::{HttpCacheEvidence, PublicCaptureRefusal};
use crate::policy::page_cache::{AcceptClass, CachedPageEntry};
use crate::policy::{
    classify_response_with_headers, is_markdown_content_type, parse_markdown_link_header,
    parse_retry_after_secs, plan_strategy, BlockReason, EscalationBackend, PageCacheKey,
    PrimaryTransport, RenderMode, ResponseClassification, SiteCache, SourceMode,
};
use crate::transport::{
    is_retryable_network_error, transport_error_kind, RequestHeaderOptions, TransportClient,
    TransportErrorKind, DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
};

#[derive(Clone, Copy)]
pub(super) enum AcquisitionMode<'a> {
    Standard,
    StaticReveal,
    ScopedSearch(&'a [String]),
    PublicEvidenceCapture { robots_client: &'a TransportClient },
}

impl AcquisitionMode<'_> {
    pub(super) fn is_public_capture(self) -> bool {
        matches!(self, Self::PublicEvidenceCapture { .. })
    }
}

fn ensure_search_site(raw: &str, sites: &[String]) -> Result<(), FetchError> {
    if !crate::search::in_any_read_scope(raw, sites) {
        return Err(FetchError::Transport(anyhow::Error::new(
            crate::transport::TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "destination outside requested search site",
            ),
        )));
    }
    Ok(())
}

pub(super) fn ensure_public_only_url(url: &url::Url) -> std::result::Result<(), FetchError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::InvalidUrl(
            "public-only fetch forbids URL userinfo credentials".to_string(),
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(FetchError::InvalidUrl("missing host".to_string()));
    };
    if crate::policy::is_local_or_private_host(host) {
        return Err(FetchError::InvalidUrl(format!(
            "public-only fetch forbids local/private host '{host}'"
        )));
    }
    Ok(())
}

pub(super) fn validate_capture_url(url: &url::Url, public_only: bool) -> Result<(), FetchError> {
    if public_only {
        ensure_public_only_url(url)?;
    }
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(FetchError::InvalidUrl(
            "evidence acquisition requires a credential-free HTTP URL".into(),
        ));
    }
    Ok(())
}

pub(super) fn map_acquisition_error(url: &str, error: anyhow::Error, limit: usize) -> FetchError {
    match error.downcast::<FetchError>() {
        Ok(error) => error,
        Err(error) => map_transport_error(url, error, limit),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_acquisition_get(
    ctx: &RuntimeContext,
    client: &crate::transport::TransportClient,
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    options: &RequestHeaderOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    mode: AcquisitionMode<'_>,
) -> anyhow::Result<crate::transport::HttpResponse> {
    let AcquisitionMode::PublicEvidenceCapture { robots_client } = mode else {
        return execute_ctx_http_get(
            ctx,
            client,
            url,
            timeout,
            max_bytes,
            options,
            RequestPurpose::TopLevelNavigation,
            authorized_origin,
            None,
        )
        .await;
    };

    let headers = capture_request_headers(options);
    let origin = super::parse_http_url(url)?;
    let mut current = origin.clone();
    let deadline = Instant::now() + timeout;
    let mut previous = None;
    for _ in 0..=10 {
        check_capture_robots(ctx, robots_client, &current, headers.public_only).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(FetchError::Timeout {
                url: current.into(),
                detail: format!("request timed out after {timeout:?}"),
            }
            .into());
        }
        let mut response = client
            .get_with_request_options(current.as_str(), remaining, max_bytes, &headers)
            .await?;
        response.cache_evidence.had_set_cookie_any_hop |= !response.set_cookies.is_empty();
        if let Some(evidence) = previous.take() {
            response.cache_evidence.merge_hop(&evidence);
        }
        if let Err(refusal) = require_public_capture_evidence(
            &response.cache_evidence,
            response.content_type.as_deref(),
        ) {
            // Preserve active challenge verdicts from origins that also disable caching.
            reject_probe_challenge(&response)?;
            return Err(refusal.into());
        }
        let location = response
            .location_header
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(location) = location.filter(|_| {
            !options.disable_redirects && matches!(response.status, 301 | 302 | 303 | 307 | 308)
        }) else {
            return Ok(response);
        };
        let next = current
            .join(location)
            .map_err(|_| blocked_capture_redirect())?;
        if !crate::policy::is_safe_redirect_url(&origin, &next)
            || !crate::policy::is_safe_redirect_url(&current, &next)
        {
            return Err(blocked_capture_redirect());
        }
        current = next;
        previous = Some(response.cache_evidence);
    }
    Err(blocked_capture_redirect())
}

pub(super) async fn check_capture_robots(
    ctx: &RuntimeContext,
    client: &crate::transport::TransportClient,
    url: &url::Url,
    public_only: bool,
) -> Result<(), FetchError> {
    validate_capture_url(url, public_only)?;
    if !ctx
        .robots
        .is_allowed_with_policy(client, url.as_str(), public_only)
        .await
    {
        return Err(FetchError::RobotsDisallowed {
            host: url.host_str().unwrap_or_default().to_owned(),
            url: url.to_string(),
        });
    }
    Ok(())
}

pub(super) fn classification_error(
    final_url: String,
    classification: ResponseClassification,
    diagnostics: &crate::transport::DiagnosticHeaders,
) -> Option<FetchError> {
    match classification {
        ResponseClassification::Challenge {
            status,
            block_reason,
            reason,
        } => Some(FetchError::Challenge {
            url: final_url,
            status,
            block_reason,
            reason,
        }),
        ResponseClassification::RateLimited {
            status,
            retry_after_secs,
        } => {
            let base = match retry_after_secs {
                Some(secs) => format!("rate limited by origin (Retry-After: {secs}s)"),
                None => "rate limited by origin".to_string(),
            };
            Some(FetchError::Blocked {
                url: final_url,
                status,
                reason: BlockReason::RateLimited,
                detail: format_block_detail(&base, diagnostics),
            })
        }
        ResponseClassification::Blocked { status, reason } => Some(FetchError::Blocked {
            url: final_url,
            status,
            reason,
            detail: format_block_detail("site blocked the request", diagnostics),
        }),
        ResponseClassification::HttpError { status } => Some(FetchError::HttpError {
            url: final_url,
            status,
        }),
        ResponseClassification::Ok | ResponseClassification::JavaScriptShell { .. } => None,
    }
}

pub(super) fn probe_classification(
    response: &crate::transport::HttpResponse,
    requested_url: Option<&str>,
) -> Result<Option<ResponseClassification>, FetchError> {
    if let Some(challenge) = crate::policy::classify::classify_definitive_challenge_headers(
        response.status,
        &response.diagnostics,
    ) {
        return Err(FetchError::Challenge {
            url: response.final_url.clone(),
            status: response.status,
            block_reason: challenge.block_reason(),
            reason: challenge.to_string(),
        });
    }
    let html = response.is_html()
        || extract::has_positive_html_prefix(&response.body, response.content_type.as_deref());
    if !(html || matches!(response.status, 403 | 429 | 503)) {
        return Ok(None);
    }
    let body = extract::decode_text_bytes_cow(&response.body, response.content_type.as_deref());
    let classification = classify_response_with_headers(
        response.status,
        html,
        requested_url,
        Some(&response.final_url),
        &body,
        &response.diagnostics,
        &mut None,
    );
    if let ResponseClassification::Challenge {
        status,
        block_reason,
        reason,
    } = classification
    {
        return Err(FetchError::Challenge {
            url: response.final_url.clone(),
            status,
            block_reason,
            reason,
        });
    }
    Ok(Some(classification))
}

pub(super) fn reject_probe_challenge(
    response: &crate::transport::HttpResponse,
) -> Result<(), FetchError> {
    probe_classification(response, None).map(|_| ())
}

pub(super) fn reject_download_probe_challenge(
    response: &crate::transport::HttpResponse,
) -> Result<(), FetchError> {
    if let Some(challenge) = crate::policy::classify::classify_definitive_challenge_headers(
        response.status,
        &response.diagnostics,
    ) {
        return Err(FetchError::Challenge {
            url: response.final_url.clone(),
            status: response.status,
            block_reason: challenge.block_reason(),
            reason: challenge.to_string(),
        });
    }
    if response.status >= 400 {
        return probe_classification(response, None).map(|_| ());
    }
    if !(200..300).contains(&response.status) {
        return Ok(());
    }
    let html_prefix =
        extract::has_positive_html_prefix(&response.body, response.content_type.as_deref());
    if !html_prefix
        && (extract::detect_binary_content_with_magic_sniff(
            response.content_type.as_deref(),
            &response.body,
            true,
        )
        .is_some()
            || !response.is_html())
    {
        return Ok(());
    }
    if let Some((block_reason, reason)) = crate::policy::classify::detect_download_2xx_challenge(
        response.status,
        &response.final_url,
        &response.body,
        response.content_type.as_deref(),
    ) {
        return Err(FetchError::Challenge {
            url: response.final_url.clone(),
            status: response.status,
            block_reason,
            reason,
        });
    }
    Ok(())
}

pub(super) fn probe_is_binary_or_html(
    response: &crate::transport::HttpResponse,
    reject_html: bool,
) -> Result<bool, FetchError> {
    let content_type = response.content_type.as_deref();
    let body = &response.body;
    reject_probe_challenge(response)?;
    if reject_html && extract::has_positive_html_prefix(body, content_type) {
        return Ok(true);
    }
    Ok(extract::detect_binary_content_full(content_type, body).is_some())
}

pub(super) fn is_terminal_acquisition_error(error: &anyhow::Error, evidence_capture: bool) -> bool {
    let kind = transport_error_kind(error);
    kind == Some(TransportErrorKind::ChallengeBlocked)
        || error
            .downcast_ref::<FetchError>()
            .is_some_and(|error| evidence_capture || matches!(error, FetchError::Challenge { .. }))
        || (evidence_capture && kind == Some(TransportErrorKind::PublicCaptureDisallowed))
}

pub(super) fn capture_request_headers(options: &RequestHeaderOptions) -> RequestHeaderOptions {
    // Construct a fresh header set before calling transport. This also bypasses
    // signer discovery, validator injection and authenticated cookie handling.
    RequestHeaderOptions {
        accept_markdown: options.accept_markdown,
        pdf_max_body_bytes: options.pdf_max_body_bytes,
        stateless_anonymous: true,
        require_public_capture_headers: true,
        force_http1: options.force_http1,
        public_only: options.public_only,
        disable_redirects: true,
        ..Default::default()
    }
}

pub(super) fn blocked_capture_redirect() -> anyhow::Error {
    crate::transport::TransportError::new(
        TransportErrorKind::RedirectBlocked,
        "blocked unsafe or excessive evidence redirects",
    )
    .into()
}

pub(super) async fn resolve_and_check_robots(
    ctx: &RuntimeContext,
    url: &str,
    apply_rewrites: bool,
    respect_robots: bool,
    public_only: bool,
) -> std::result::Result<(url::Url, String), FetchError> {
    let parsed = parse_http_url(url)?;
    if public_only {
        ensure_public_only_url(&parsed)?;
    }
    let effective = resolve_target_url(ctx, &parsed, apply_rewrites);
    if public_only {
        ensure_public_only_url(&effective)?;
    }
    let host = effective
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?
        .to_string();

    if respect_robots {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        if !ctx
            .robots
            .is_allowed_with_policy(&robots_client, effective.as_str(), public_only)
            .await
        {
            return Err(FetchError::RobotsDisallowed {
                host,
                url: effective.to_string(),
            });
        }
    }

    Ok((effective, host))
}

/// Per-attempt acquisition inputs for [`acquire_page`], replacing positional parameter lists.
pub(super) struct AcquireRequest<'a> {
    pub(super) override_client: Option<&'a TransportClient>,
    pub(super) parsed: &'a url::Url,
    pub(super) render_mode: RenderMode,
    pub(super) source_mode: SourceMode,
    pub(super) wait_for_selector: Option<&'a str>,
    pub(super) respect_robots: bool,
    pub(super) reveal: crate::extract::RevealPolicy,
    pub(super) scroll_steps: usize,
    pub(super) no_cache: bool,
    pub(super) public_only: bool,
    pub(super) authorized_origin: Option<&'a CanonicalOrigin>,
    pub(super) collect_links: bool,
    pub(super) expected_sha256: Option<&'a str>,
    pub(super) mode: AcquisitionMode<'a>,
}

pub(super) async fn acquire_page(
    ctx: &RuntimeContext,
    req: AcquireRequest<'_>,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let evidence_capture = req.mode.is_public_capture();
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let expected_for_store = req.expected_sha256.filter(|_| !static_probe);
    let effective_selector = req.wait_for_selector.or_else(|| {
        req.parsed
            .host_str()
            .and_then(|host| ctx.rules.get(host))
            .and_then(|r| r.wait_for_selector.as_deref())
    });
    let accept_class = effective_accept_class(ctx, req.parsed, req.source_mode);
    let mut page = acquire_page_inner(ctx, &req, accept_class, effective_selector, trace).await?;
    maybe_store_daemon_digest(
        ctx,
        req.parsed,
        accept_class,
        effective_selector,
        req.reveal,
        req.scroll_steps,
        req.no_cache,
        evidence_capture,
        static_probe,
        req.override_client.is_some(),
        expected_for_store,
        &mut page,
    )
    .await;
    Ok(page)
}

async fn acquire_page_inner(
    ctx: &RuntimeContext,
    req: &AcquireRequest<'_>,
    accept_class: AcceptClass,
    effective_selector: Option<&str>,
    mut trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AcquireRequest {
        override_client,
        parsed,
        render_mode,
        source_mode,
        wait_for_selector: _,
        respect_robots,
        reveal,
        scroll_steps,
        no_cache,
        public_only,
        authorized_origin,
        collect_links,
        expected_sha256,
        mode,
    } = *req;
    let evidence_capture = mode.is_public_capture();
    let static_probe = matches!(mode, AcquisitionMode::StaticReveal);
    let site = match mode {
        AcquisitionMode::ScopedSearch(site) => Some(site),
        _ => None,
    };
    // Only the selected representation must match. An incomplete static page
    // may still need browser rendering, but must never seed or renew the cache.
    let probe_pin = expected_sha256.filter(|_| static_probe);
    let expected_sha256 = expected_sha256.filter(|_| !static_probe);
    let start = Instant::now();
    if public_only {
        ensure_public_only_url(parsed)?;
    }
    let url_str = parsed.as_str();
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?;

    let rule = ctx.rules.get(host);
    let site_key = SiteCache::key(parsed);
    let mut effective_accept_markdown = matches!(accept_class, AcceptClass::MarkdownNegotiate);
    let cache_eligible =
        !evidence_capture && page_cache_phase_a_eligible(ctx, parsed, render_mode, no_cache)?;
    let html_key = PageCacheKey::build(parsed, AcceptClass::Html).key_hex();
    let cache_key = cache_eligible.then(|| {
        if effective_accept_markdown {
            PageCacheKey::build(parsed, AcceptClass::MarkdownNegotiate).key_hex()
        } else {
            html_key.clone()
        }
    });
    let lookup = match cache_key.as_ref() {
        Some(key) => Some(
            ctx.page_cache
                .lookup_for_acquisition_async(key.clone(), now_unix_secs())
                .await,
        ),
        None => None,
    };
    let compatible = |entry: &CachedPageEntry| {
        entry.replay_allowed(public_only, respect_robots)
            && (source_mode == SourceMode::Literal
                || entry.markdown_discovery_checked
                || entry.strategy == "markdown_mirror"
                || entry.strategy == "markdown_negotiated"
                || entry.strategy == "pdf")
            && (!entry.is_mirror_representation()
                || (source_mode != SourceMode::Literal
                    && (!collect_links || entry.navigational_links.is_some())))
    };
    // A learned browser preference must not preempt a fresh representation
    // for the effective Accept class. Explicit render rules still take priority.
    let fresh = matches!(&lookup, Some((crate::policy::PageCacheLookup::Fresh(entry), _, _)) if compatible(entry));
    let learned = ctx.site_cache.get(&site_key);
    let preserve_browser = no_cache
        && learned
            .as_ref()
            .is_some_and(|h| matches!(h.strategy.as_str(), "cef" | "cdp"));
    let cached = learned.filter(|hint| {
        !fresh
            && hint.applies_to_source(
                source_mode,
                effective_accept_markdown,
                no_cache,
                lookup.as_ref().map(|(entry, _, _)| entry),
                &html_key,
            )
    });
    let cef_proxy = ctx.config.proxy.cef_proxy_arg();
    let cef_available =
        !evidence_capture && !public_only && ctx.cef.is_available() && cef_proxy.is_ok();
    let cdp_renderer = if evidence_capture || public_only {
        None
    } else {
        ctx.cdp_renderer()
    };
    let cdp_available = cdp_renderer.is_some();

    if render_mode == RenderMode::Cef {
        if let Some(t) = trace.as_deref_mut() {
            t.set_strategy("cef");
        }
        if let Err(reason) = cef_proxy {
            return Err(FetchError::CefUnavailable(reason));
        }
        if !cef_available {
            return Err(FetchError::CefUnavailable(format!(
                "render=cef requested but pleb-renderer was not found; install CEF ({}) or use --render cdp with --cdp-url",
                crate::transport::cef::rebuild_command_hint()
            )));
        }
    }
    if render_mode == RenderMode::Cdp {
        if let Some(t) = trace.as_deref_mut() {
            t.set_strategy("cdp");
        }
        if ctx.config.proxy.is_active() {
            return Err(FetchError::cdp_proxy_bypass());
        }
        if !cdp_available {
            return Err(FetchError::CdpUnavailable(
                "render=cdp requested but --cdp-url / PLEB_CDP_URL is not configured".to_string(),
            ));
        }
    }

    let plan = if evidence_capture
        || public_only
        || (ctx.is_authenticated() && render_mode != RenderMode::Cdp)
    {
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

    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let max_bytes = if evidence_capture {
        max_bytes.min(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES)
    } else {
        max_bytes
    };
    let pdf_max_body_bytes = Some(
        ctx.config
            .max_response_bytes
            .map(|limit| limit.min(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES))
            .unwrap_or(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES),
    );
    if !fresh {
        if let Some(page) = try_daemon_digest_lookup(
            ctx,
            parsed,
            host,
            render_mode,
            source_mode,
            accept_class,
            effective_selector,
            reveal,
            scroll_steps,
            respect_robots,
            no_cache,
            public_only,
            collect_links,
            evidence_capture,
            static_probe,
            override_client.is_some(),
            expected_sha256,
            max_bytes,
            pdf_max_body_bytes,
        )
        .await?
        {
            return Ok(page);
        }
    }

    let mut fallback_used = false;
    if plan.primary == PrimaryTransport::Cdp {
        if let Some(t) = trace.as_deref_mut() {
            t.set_strategy("cdp");
        }
        let Some(cdp) = cdp_renderer.as_deref() else {
            return Err(FetchError::CdpUnavailable(
                "CDP renderer is not configured".to_string(),
            ));
        };
        match acquire_via_cdp(
            ctx,
            cdp,
            &site_key,
            url_str,
            effective_selector,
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
                if render_mode == RenderMode::Auto && matches!(err, FetchError::Timeout { .. }) {
                    ctx.site_cache.record(&site_key, "cdp_timeout", timing_ms);
                }
                if is_non_fallback_render_error(&err) || !plan.allow_cronet_fallback {
                    return Err(err);
                }
                crate::log::warn!(
                    "CDP render failed for {}: {}; falling back to network transport",
                    host,
                    err
                );
                fallback_used = true;
            }
        }
    } else if plan.primary == PrimaryTransport::Cef {
        if let Some(t) = trace.as_deref_mut() {
            t.set_strategy("cef");
        }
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
            Ok((cef_res, parsed_html)) => {
                return classify_cef_result(ctx, url_str, start, cef_res, parsed_html, false);
            }
            Err(err) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                if matches!(err, FetchError::Timeout { .. }) {
                    ctx.site_cache.record(&site_key, "cef_timeout", timing_ms);
                }
                if is_non_fallback_render_error(&err)
                    || matches!(err, FetchError::CefUnavailable(_))
                    || !plan.allow_cronet_fallback
                {
                    return Err(err);
                }
                crate::log::warn!(
                    "CEF render failed for {}: {}; falling back to network transport",
                    host,
                    err
                );
                fallback_used = true;
            }
        }
    }

    let mut cache_gen = None;
    let mut observed_revision = None;
    let mut stale_evict_revision = None;
    let mut stale_entry = None;
    if let Some((lookup, gen, revision)) = lookup {
        observed_revision = revision;
        cache_gen = Some(gen);
        match lookup {
            crate::policy::PageCacheLookup::Fresh(entry) if compatible(&entry) => {
                check_cached_robots(ctx, &entry, host, respect_robots, public_only).await?;
                let entry_limit = crate::transport::effective_response_body_limit(
                    crate::transport::BodySizeLimits {
                        base: max_bytes,
                        pdf: pdf_max_body_bytes,
                    },
                    entry.content_type.as_deref(),
                    &entry.final_url,
                );
                if entry.body.len() > entry_limit {
                    return Err(FetchError::ResponseTooLarge {
                        url: entry.final_url,
                        limit_bytes: entry_limit,
                    });
                }
                return Ok(cached_entry_to_acquired_page(entry, None));
            }
            crate::policy::PageCacheLookup::Stale(entry)
                if compatible(&entry) && entry.supports_conditional_revalidation() =>
            {
                check_cached_robots(ctx, &entry, host, respect_robots, public_only).await?;
                if probe_pin.is_none_or(|pin| sha256_hex(&entry.body).eq_ignore_ascii_case(pin)) {
                    stale_evict_revision = Some(entry.revision);
                    stale_entry = Some(entry);
                }
            }
            // Stale `markdown_mirror` aliases, stale redirected entries, and incompatible
            // stale records must not enter ordinary conditional HTML revalidation (which
            // could store mirror bytes under the HTML key with a non-mirror strategy or
            // perpetuate a stale redirect target). Rediscover from the original request URL
            // while retaining the observed revision for CAS replacement/eviction.
            crate::policy::PageCacheLookup::Stale(entry) if !static_probe => {
                stale_evict_revision = Some(entry.revision);
            }
            crate::policy::PageCacheLookup::Miss if !static_probe => {
                stale_evict_revision = revision;
            }
            _ => {}
        }
    }
    let evict_stale_revision = async || {
        if let (Some(gen), Some(key), Some(rev)) =
            (cache_gen, cache_key.as_deref(), stale_evict_revision)
        {
            let _ = ctx
                .page_cache
                .evict_if_matches_async(gen, key.to_string(), rev)
                .await;
        }
    };

    let mut retried_406 = false;
    let mut retried_429 = false;
    let mut retried_network = false;
    let mut retried_unconditional = false;
    let mut skip_cache_admit = false;
    let mut used_http1_fallback = false;
    let mut previous_network_evidence = HttpCacheEvidence {
        verified_public_egress: public_only,
        redirect_urls: stale_entry
            .as_ref()
            .map(|e| e.redirect_urls.clone())
            .unwrap_or_default(),
        cache_evidence_complete: true,
        ..Default::default()
    };
    let lazy_client;
    let client = match override_client {
        Some(c) => c,
        None => {
            lazy_client = ctx.client().map_err(FetchError::Transport)?;
            &lazy_client
        }
    };
    let mut network_strategy = if public_only {
        "http1"
    } else {
        client.transport_name()
    };
    if let Some(t) = trace.as_deref_mut() {
        t.set_strategy(network_strategy);
        if fallback_used {
            t.escalated = true;
        }
    }
    let mut current_url = stale_entry
        .as_ref()
        .map(|e| e.final_url.clone())
        .unwrap_or_else(|| url_str.to_string());
    let mut visited_refresh = std::collections::HashSet::from([current_url.clone()]);
    let http_deadline = Instant::now() + ctx.config.timeout;
    let (
        status,
        final_url,
        content_type,
        link_header,
        diagnostics,
        cache_evidence,
        is_html,
        raw_body,
        fresh_digest,
        mut parsed_html,
        classification,
    ) = {
        const MAX_META_REFRESH_HOPS: usize = 3;
        let mut hop = 0usize;
        loop {
            // Check the next hop before issuing any request. Includes HTML
            // refreshes as well as HTTP redirects and the initial destination.
            if let Some(site) = site {
                ensure_search_site(&current_url, site)?;
            }
            let remaining_now = http_deadline.saturating_duration_since(Instant::now());
            if remaining_now.is_zero() {
                return Err(FetchError::Timeout {
                    url: current_url,
                    detail: format!("request timed out after {:?}", ctx.config.timeout),
                });
            }
            if let Ok(cur_parsed) = url::Url::parse(&current_url) {
                if public_only {
                    ensure_public_only_url(&cur_parsed)?;
                }
                if !cur_parsed.username().is_empty() || cur_parsed.password().is_some() {
                    previous_network_evidence
                        .record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
                }
                if !evidence_capture
                    && ctx
                        .web_bot_auth_signer_for_url(&cur_parsed)
                        .map_err(FetchError::Transport)?
                        .is_some()
                {
                    previous_network_evidence
                        .record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
                }
            }
            let send_validators = hop == 0
                && !retried_unconditional
                && stale_entry
                    .as_ref()
                    .is_some_and(|e| e.final_url == current_url);
            let mut req_opts = RequestHeaderOptions {
                accept_markdown: effective_accept_markdown,
                stateless_anonymous: cache_eligible,
                public_only,
                force_http1: used_http1_fallback,
                disable_redirects: send_validators || site.is_some(),
                pdf_max_body_bytes,
                if_none_match: send_validators
                    .then(|| stale_entry.as_ref().and_then(|e| e.etag.clone()))
                    .flatten(),
                if_modified_since: send_validators
                    .then(|| stale_entry.as_ref().and_then(|e| e.last_modified.clone()))
                    .flatten(),
                ..Default::default()
            };
            let primary_res = if used_http1_fallback {
                let remaining = remaining_now.max(Duration::from_millis(1));
                let h1_client = ctx.http1_fallback_client().map_err(FetchError::Transport)?;
                execute_acquisition_get(
                    ctx,
                    &h1_client,
                    &current_url,
                    remaining,
                    max_bytes,
                    &req_opts,
                    authorized_origin,
                    mode,
                )
                .await
            } else {
                execute_acquisition_get(
                    ctx,
                    client,
                    &current_url,
                    remaining_now.max(Duration::from_millis(1)),
                    max_bytes,
                    &req_opts,
                    authorized_origin,
                    mode,
                )
                .await
            };
            let resp = match primary_res {
                Ok(resp) => resp,
                Err(primary_err) => {
                    if is_terminal_acquisition_error(&primary_err, evidence_capture) {
                        return Err(map_acquisition_error(&current_url, primary_err, max_bytes));
                    }
                    let remaining = http_deadline.saturating_duration_since(Instant::now());
                    if !retried_network
                        && is_retryable_network_error(&primary_err)
                        && remaining >= Duration::from_millis(250)
                    {
                        retried_network = true;
                        if ctx.is_authenticated() {
                            crate::log::debug!(
                                "authenticated primary transport failed; trying ephemeral HTTP/1.1 fallback origin={} kind={:?}",
                                sanitize_diagnostic_origin(&current_url),
                                transport_error_kind(&primary_err),
                            );
                        } else {
                            crate::log::debug!(
                                "primary transport failed with retryable network error; trying HTTP/1.1 fallback url={current_url} error={primary_err}",
                            );
                        }
                        req_opts.force_http1 = true;
                        let h1_res = match ctx.http1_fallback_client() {
                            Ok(h1_client) => execute_acquisition_get(
                                ctx,
                                &h1_client,
                                &current_url,
                                remaining,
                                max_bytes,
                                &req_opts,
                                authorized_origin,
                                mode,
                            )
                            .await
                            .map(|resp| (h1_client.transport_name(), resp)),
                            Err(err) => Err(err),
                        };
                        match h1_res {
                            Ok((h1_strategy, h1_resp)) => {
                                if cfg!(feature = "cronet")
                                    && plan.escalation == EscalationBackend::None
                                    && matches!(h1_resp.status, 403 | 503)
                                {
                                    reject_probe_challenge(&h1_resp)?;
                                    return Err(map_acquisition_error(
                                        &current_url,
                                        primary_err,
                                        max_bytes,
                                    ));
                                }
                                fallback_used = true;
                                used_http1_fallback = true;
                                network_strategy = h1_strategy;
                                if let Some(t) = trace.as_deref_mut() {
                                    t.set_strategy(h1_strategy);
                                    t.escalated = true;
                                }
                                h1_resp
                            }
                            Err(h1_err) => {
                                if is_terminal_acquisition_error(&h1_err, evidence_capture) {
                                    return Err(map_acquisition_error(
                                        &current_url,
                                        h1_err,
                                        max_bytes,
                                    ));
                                }
                                if ctx.is_authenticated() {
                                    crate::log::debug!(
                                        "authenticated HTTP/1.1 fallback failed origin={} kind={:?}",
                                        sanitize_diagnostic_origin(&current_url),
                                        transport_error_kind(&h1_err),
                                    );
                                } else {
                                    crate::log::debug!(
                                        "HTTP/1.1 fallback failed after primary network error url={current_url} error={h1_err}",
                                    );
                                }
                                if matches!(plan.escalation, EscalationBackend::Cef)
                                    || (matches!(plan.escalation, EscalationBackend::Cdp)
                                        && cdp_renderer.is_some())
                                {
                                    if let Some(t) = trace.as_deref_mut() {
                                        t.escalated = true;
                                        t.set_strategy(
                                            if matches!(plan.escalation, EscalationBackend::Cdp) {
                                                "cdp"
                                            } else {
                                                "cef"
                                            },
                                        );
                                    }
                                }
                                if let Some(escalated) = try_network_error_browser_escalation(
                                    ctx,
                                    plan.escalation,
                                    cdp_renderer.as_deref(),
                                    &site_key,
                                    start,
                                    &current_url,
                                    effective_selector,
                                )
                                .await
                                {
                                    return escalated;
                                }
                                return Err(map_acquisition_error(
                                    &current_url,
                                    primary_err,
                                    max_bytes,
                                ));
                            }
                        }
                    } else {
                        return Err(map_acquisition_error(&current_url, primary_err, max_bytes));
                    }
                }
            };
            let status = resp.status;
            let final_url = resp.final_url.clone();
            if let Some(site) = site {
                ensure_search_site(&final_url, site)?;
            }
            let mut content_type = resp.content_type.clone();
            let link_header = resp.link_header.clone();
            let location_header = resp.location_header.clone();
            let diagnostics = resp.diagnostics.clone();
            let mut cache_evidence = resp.cache_evidence.clone();
            cache_evidence.markdown_discovery_checked = source_mode != SourceMode::Literal;
            cache_evidence.merge_hop(&previous_network_evidence);
            previous_network_evidence = cache_evidence.clone();

            if (send_validators || site.is_some()) && matches!(status, 301 | 302 | 303 | 307 | 308)
            {
                if let Some(loc) = location_header.as_deref() {
                    let cur_parsed = url::Url::parse(&current_url).ok();
                    let target = cur_parsed
                        .as_ref()
                        .and_then(|base| base.join(loc).ok())
                        .or_else(|| url::Url::parse(loc).ok());
                    let Some(target) = target else {
                        return Err(FetchError::Transport(anyhow::Error::new(
                            crate::transport::TransportError::new(
                                TransportErrorKind::RedirectBlocked,
                                format!("blocked unsafe redirect to {loc}"),
                            ),
                        )));
                    };
                    if let Some(site) = site {
                        ensure_search_site(target.as_str(), site)?;
                    }
                    if previous_network_evidence.redirect_urls.len() >= 10
                        || !crate::policy::is_safe_redirect_url(parsed, &target)
                        || (public_only && ensure_public_only_url(&target).is_err())
                    {
                        return Err(FetchError::Transport(anyhow::Error::new(
                            crate::transport::TransportError::new(
                                TransportErrorKind::RedirectBlocked,
                                format!("blocked unsafe redirect to {target}"),
                            ),
                        )));
                    }
                    if !evidence_capture && respect_robots {
                        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
                        if !ctx
                            .robots
                            .is_allowed_with_policy(&robots_client, target.as_str(), public_only)
                            .await
                        {
                            return Err(FetchError::RobotsDisallowed {
                                host: target.host_str().unwrap_or(host).to_string(),
                                url: target.to_string(),
                            });
                        }
                    }
                    previous_network_evidence
                        .redirect_urls
                        .push(target.to_string());
                    retried_unconditional = true;
                    current_url = target.into();
                    continue;
                }
            }

            if status == 304 && send_validators {
                if final_url == current_url {
                    if let (Some(stale), Some(key_hex), Some(gen)) =
                        (stale_entry.take(), cache_key.as_ref(), cache_gen)
                    {
                        if let Some((refreshed, digest)) = revalidate_cached_page(
                            ctx,
                            gen,
                            key_hex,
                            stale,
                            &cache_evidence,
                            expected_sha256.or(probe_pin),
                        )
                        .await?
                        {
                            let entry_limit = crate::transport::effective_response_body_limit(
                                crate::transport::BodySizeLimits {
                                    base: max_bytes,
                                    pdf: pdf_max_body_bytes,
                                },
                                refreshed.content_type.as_deref(),
                                &refreshed.final_url,
                            );
                            if refreshed.body.len() > entry_limit {
                                return Err(FetchError::ResponseTooLarge {
                                    url: refreshed.final_url,
                                    limit_bytes: entry_limit,
                                });
                            }
                            return Ok(cached_entry_to_acquired_page(refreshed, Some(digest)));
                        }
                    }
                }
                // 304 lost a revision/eviction race or changed URI: retry unconditionally
                // and skip cache admission so the retry cannot overwrite a newer record or
                // resurrect an evicted entry.
                skip_cache_admit = true;
                retried_unconditional = true;
                current_url = url_str.to_string();
                continue;
            }

            if !evidence_capture && respect_robots && final_url != url_str {
                let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
                if !ctx
                    .robots
                    .is_allowed_with_policy(&robots_client, &final_url, public_only)
                    .await
                {
                    reject_probe_challenge(&resp)?;
                    return Err(FetchError::RobotsDisallowed {
                        host: url::Url::parse(&final_url)
                            .ok()
                            .and_then(|u| u.host_str().map(str::to_string))
                            .unwrap_or_else(|| host.to_string()),
                        url: final_url,
                    });
                }
            }

            let declared_html = matches!(
                extract::extract_mime(content_type.as_deref()).as_deref(),
                Some("text/html" | "application/xhtml+xml")
            );
            let sniffed_html =
                extract::has_positive_html_prefix(&resp.body, content_type.as_deref());
            let is_html = resp.is_html() || sniffed_html;
            cache_evidence.markdown_discovery_checked |= !is_html;

            if status == 406 && effective_accept_markdown && !retried_406 {
                effective_accept_markdown = false;
                retried_406 = true;
                retried_unconditional = true;
                continue;
            }
            if status == 429 && !retried_429 {
                reject_probe_challenge(&resp)?;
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

            let fresh_digest = evidence_capture.then(|| sha256_hex(&resp.body));
            if status < 400 && status != 206 {
                let final_path = url::Url::parse(&final_url)
                    .map(|url| url.path().to_owned())
                    .unwrap_or_else(|_| parsed.path().to_owned());
                let verified_pdf = !sniffed_html
                    && extract::is_verified_pdf_payload(
                        content_type.as_deref(),
                        &final_path,
                        &resp.body,
                    );
                if evidence_capture && !verified_pdf && resp.body.len() > max_bytes {
                    return Err(FetchError::ResponseTooLarge {
                        url: final_url,
                        limit_bytes: max_bytes,
                    });
                }
                if sniffed_html && !declared_html && !evidence_capture {
                    content_type = Some(extract::html_content_type(content_type.as_deref()));
                }
                if verified_pdf {
                    let can_store = !evidence_capture
                        && !retried_406
                        && can_admit_final_urls(ctx, &final_url, None)
                        && ctx.page_cache.can_admit_store(
                            status,
                            ContentOutcome::Complete,
                            resp.body.len(),
                            &cache_evidence,
                            now_unix_secs(),
                        );
                    if !can_store {
                        evict_stale_revision().await;
                    }
                    let acquired_sha256 = verify_acquired_digest(
                        fresh_digest.unwrap_or_else(|| sha256_hex(&resp.body)),
                        expected_sha256,
                    )?;
                    let pending_pdf_cache = match (cache_key.clone(), cache_gen) {
                        (Some(key_hex), Some(gen)) if can_store && !skip_cache_admit => {
                            let stale_revision = observed_revision;
                            Some(PendingPdfCacheCommit {
                                cache_gen: gen,
                                key_hex,
                                request_url: url_str.to_string(),
                                stale_revision,
                                evidence: cache_evidence.clone(),
                            })
                        }
                        _ => None,
                    };
                    if !evidence_capture && !static_probe && !preserve_browser {
                        ctx.site_cache.record(
                            &site_key,
                            network_strategy,
                            start.elapsed().as_millis() as u64,
                        );
                    }
                    return Ok(AcquiredPage {
                        cache_evidence: Some(cache_evidence),
                        body: resp.body,
                        body_is_utf8: false,
                        acquired_sha256: Some(acquired_sha256),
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
                        capture_meta: Default::default(),
                        pending_pdf_cache,
                        mirror_metadata: None,
                        navigational_links: Vec::new(),
                    });
                }
                let binary = if evidence_capture {
                    extract::detect_evidence_binary_content(content_type.as_deref(), &resp.body)
                } else if !sniffed_html || declared_html {
                    extract::detect_binary_for_path(
                        content_type.as_deref(),
                        &resp.body,
                        &final_path,
                        false,
                    )
                } else {
                    extract::detect_binary_content_full(content_type.as_deref(), &resp.body)
                };
                if let Some(detected_mime) = binary {
                    return Err(FetchError::UnsupportedContentType {
                        url: final_url,
                        content_type: detected_mime.or(content_type),
                        byte_count: resp.body.len(),
                        reason: super::UnsupportedContentReason::BinaryPayload,
                    });
                }
            }

            // Avoid decoding full multi-MiB structured data bodies (JSON/NDJSON/CSV/TSV)
            // during HTML classification; extraction bounds raw bytes before UTF-8 decoding.
            let is_structured_data = !is_html
                && extract::data::detect_data_format(
                    extract::extract_mime(content_type.as_deref()).as_deref(),
                )
                .is_some();
            let raw_body = resp.body;
            let mut parsed_html = None;
            let body = if is_structured_data {
                let prefix_len = raw_body.len().min(64 * 1024);
                extract::decode_text_bytes_cow(&raw_body[..prefix_len], content_type.as_deref())
            } else {
                extract::decode_text_bytes_cow(&raw_body, content_type.as_deref())
            };
            let mut cached_classification = None;
            if status == 200
                && is_html
                && hop < MAX_META_REFRESH_HOPS
                && extract::dom::may_contain_meta_refresh(&body)
            {
                let cls = classify_response_with_headers(
                    status,
                    true,
                    Some(url_str),
                    Some(&final_url),
                    &body,
                    &diagnostics,
                    &mut parsed_html,
                );
                if let ResponseClassification::Challenge {
                    status,
                    block_reason,
                    reason,
                } = cls
                {
                    return Err(FetchError::Challenge {
                        url: final_url,
                        status,
                        block_reason,
                        reason,
                    });
                }
                cached_classification = Some(cls);
                let page_url = url::Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
                let refresh_target = match parsed_html
                    .get_or_insert_with(|| ParsedHtml::parse(&body))
                    .inspect_meta_refresh(&page_url)
                {
                    Some(Ok(url)) => Some(url),
                    Some(Err(())) => {
                        return Err(FetchError::InvalidUrl(
                            "meta-refresh redirect URL must not contain userinfo credentials"
                                .to_string(),
                        ));
                    }
                    None => None,
                };
                if let Some(next_url) = refresh_target {
                    if public_only && ensure_public_only_url(&next_url).is_err() {
                        return Err(FetchError::Transport(anyhow::Error::new(
                            crate::transport::TransportError::new(
                                TransportErrorKind::RedirectBlocked,
                                "blocked non-public meta-refresh redirect",
                            ),
                        )));
                    }
                    let blocked_auth_pivot = if let Some(auth_origin) = authorized_origin {
                        if auth_origin.scheme() == "https" && next_url.scheme() != "https" {
                            return Err(FetchError::Transport(anyhow::Error::new(
                                crate::transport::TransportError::new(
                                    TransportErrorKind::RedirectBlocked,
                                    "blocked https-to-http meta-refresh downgrade",
                                ),
                            )));
                        }
                        CanonicalOrigin::from_url(&next_url).ok().as_ref() != Some(auth_origin)
                    } else {
                        false
                    };
                    if !blocked_auth_pivot {
                        let next_str = next_url.to_string();
                        if visited_refresh.insert(next_str.clone()) {
                            if !evidence_capture && respect_robots {
                                let robots_client =
                                    ctx.robots_client().map_err(FetchError::Transport)?;
                                if !ctx
                                    .robots
                                    .is_allowed_with_policy(&robots_client, &next_str, public_only)
                                    .await
                                {
                                    return Err(FetchError::RobotsDisallowed {
                                        host: next_url.host_str().unwrap_or(host).to_string(),
                                        url: next_str,
                                    });
                                }
                            }
                            previous_network_evidence
                                .redirect_urls
                                .push(next_str.clone());
                            current_url = next_str;
                            hop += 1;
                            continue;
                        }
                    }
                }
            }

            let classification = cached_classification.unwrap_or_else(|| {
                classify_response_with_headers(
                    status,
                    is_html,
                    Some(url_str),
                    Some(&final_url),
                    &body,
                    &diagnostics,
                    &mut parsed_html,
                )
            });
            drop(body);

            break (
                status,
                final_url,
                content_type,
                link_header,
                diagnostics,
                cache_evidence,
                is_html,
                raw_body,
                fresh_digest,
                parsed_html,
                classification,
            );
        }
    };
    let parse_html =
        |raw: &[u8], ct: Option<&str>| ParsedHtml::parse(&extract::decode_text_bytes_cow(raw, ct));

    // Only an organic shell/block with a checked, absent alternate can
    // suppress future discovery. A transport failure has no HTML evidence.
    let required_for = if source_mode == SourceMode::Auto
        && is_html
        && plan.escalation == EscalationBackend::Cef
        && matches!(
            classification,
            ResponseClassification::JavaScriptShell { .. } | ResponseClassification::Blocked { .. }
        ) {
        let base = url::Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
        let advertised = link_header
            .as_deref()
            .and_then(|h| parse_markdown_link_header(h, &base))
            .or_else(|| {
                parsed_html
                    .get_or_insert_with(|| parse_html(&raw_body, content_type.as_deref()))
                    .markdown_advertisement(&base, true)
            });
        advertised.is_none().then_some(html_key.as_str())
    } else {
        None
    };

    let record_network_page = async |body: Vec<u8>,
                                     fresh_digest: Option<String>,
                                     final_url: String,
                                     extract_base_url: Option<url::Url>,
                                     content_type: Option<String>,
                                     strategy: &str,
                                     parsed,
                                     mirror_metadata: Option<
        crate::policy::page_cache::MirrorMetadata,
    >,
                                     navigational_links: super::NavigationLinks,
                                     admit_evidence: &HttpCacheEvidence|
           -> Result<AcquiredPage, FetchError> {
        let now = now_unix_secs();
        let can_store = !evidence_capture
            && (strategy != "markdown_mirror"
                || html_covers_markdown(&cache_evidence, admit_evidence, now))
            && !retried_406
            && can_admit_final_urls(ctx, &final_url, extract_base_url.as_ref())
            && ctx.page_cache.can_admit_store(
                status,
                ContentOutcome::Complete,
                body.len(),
                admit_evidence,
                now,
            );
        if !can_store {
            evict_stale_revision().await;
        }
        let acquired_sha256 = verify_acquired_digest(
            fresh_digest.unwrap_or_else(|| sha256_hex(&body)),
            expected_sha256,
        )?;
        // Self-negotiation uses only the independent Markdown key below.
        // Never alias that response to the initial HTML Accept class.
        let negotiated_after_html = strategy == "markdown_negotiated" && mirror_metadata.is_some();
        if can_store
            && !skip_cache_admit
            && !negotiated_after_html
            && probe_pin.is_none_or(|pin| acquired_sha256.eq_ignore_ascii_case(pin))
        {
            if let (Some(key_hex), Some(gen)) = (cache_key.as_ref(), cache_gen) {
                let stale = cache_key.clone().zip(observed_revision);
                ctx.page_cache
                    .commit_or_evict_async(
                        gen,
                        key_hex.clone(),
                        stale,
                        crate::policy::PageCacheStoreInput {
                            request_url: url_str.to_string(),
                            final_url: final_url.clone(),
                            extract_base_url: extract_base_url.as_ref().map(|u| u.to_string()),
                            navigational_links: (strategy == "markdown_mirror")
                                .then(|| cache_navigation(&navigational_links)),
                            status_code: status,
                            content_type: content_type.clone(),
                            strategy: strategy.to_string(),
                            content_outcome: ContentOutcome::Complete,
                            body: &body,
                        },
                        admit_evidence,
                        now,
                        &acquired_sha256,
                        mirror_metadata.clone(),
                    )
                    .await;
            }
        }
        if !evidence_capture && !static_probe && !preserve_browser {
            ctx.site_cache.record(
                &site_key,
                network_strategy,
                start.elapsed().as_millis() as u64,
            );
        }
        Ok(AcquiredPage {
            cache_evidence: Some(admit_evidence.clone()),
            body,
            body_is_utf8: false,
            acquired_sha256: Some(acquired_sha256),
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
            capture_meta: Default::default(),
            pending_pdf_cache: None,
            mirror_metadata,
            navigational_links,
        })
    };

    match classification {
        ResponseClassification::Ok => {
            if effective_accept_markdown
                && !is_html
                && status < 400
                && is_markdown_content_type(content_type.as_deref())
            {
                return record_network_page(
                    raw_body,
                    fresh_digest,
                    final_url,
                    None,
                    content_type,
                    "markdown_negotiated",
                    None,
                    None,
                    Vec::new(),
                    &cache_evidence,
                )
                .await;
            }

            let mut fallback = None;
            if source_mode != SourceMode::Literal && status == 200 && is_html {
                let already_negotiated = effective_accept_markdown
                    || retried_406
                    || is_markdown_content_type(content_type.as_deref());
                let base = url::Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
                let advertised = link_header
                    .as_deref()
                    .and_then(|h| parse_markdown_link_header(h, &base))
                    .or_else(|| {
                        parsed_html
                            .get_or_insert_with(|| parse_html(&raw_body, content_type.as_deref()))
                            .markdown_advertisement(
                                &base,
                                !already_negotiated && source_mode == SourceMode::Auto,
                            )
                    });
                let had_advertisement = advertised.is_some();
                if let Some(mirror) = try_fetch_markdown_mirror(
                    ctx,
                    client,
                    parsed,
                    &final_url,
                    advertised,
                    already_negotiated,
                    source_mode,
                    respect_robots,
                    max_bytes,
                    authorized_origin,
                    cache_eligible,
                    public_only,
                    mode,
                )
                .await?
                {
                    let nav_base = url::Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
                    let mut nav_bytes = 0;
                    let html = parsed_html
                        .get_or_insert_with(|| parse_html(&raw_body, content_type.as_deref()));
                    let meta = html.document_metadata();
                    let metadata = crate::policy::page_cache::MirrorMetadata {
                        title: html.title().filter(|t| t.len() <= 4096),
                        author: meta.author,
                        published_date: meta.published_date,
                    };
                    let self_request = mirror.self_request;
                    let nav_links = html
                        .navigation_links(&nav_base)
                        .into_iter()
                        .take(256)
                        .take_while(|(url, title, priority)| {
                            nav_bytes += serde_json::to_vec(&(url.as_str(), title, priority))
                                .map_or(32 * 1024, |link| link.len() + 1);
                            nav_bytes <= 32 * 1024
                        })
                        .collect();
                    // The HTML alias and evidence capture require both hops. The
                    // independent representation carries only its own redirect chain.
                    let mut combined = mirror.cache_evidence.clone();
                    combined.markdown_discovery_checked = true;
                    combined.merge_hop(&cache_evidence);
                    let cache_html =
                        html_covers_markdown(&cache_evidence, &combined, now_unix_secs());
                    let mut page = record_network_page(
                        mirror.body,
                        mirror.fresh_digest,
                        final_url,
                        Some(mirror.url.clone()),
                        mirror
                            .content_type
                            .clone()
                            .or_else(|| Some("text/markdown".to_string())),
                        if self_request {
                            "markdown_negotiated"
                        } else {
                            "markdown_mirror"
                        },
                        None,
                        Some(metadata),
                        nav_links,
                        &combined,
                    )
                    .await?;
                    page.cached = mirror.cached;
                    if let (Some((key, gen, revision)), Some(digest)) =
                        (mirror.lookup, page.acquired_sha256.as_deref())
                    {
                        if !skip_cache_admit && (self_request || mirror.url != *parsed) {
                            if PageCacheKey::build(&mirror.url, AcceptClass::MarkdownNegotiate)
                                .key_hex()
                                != key
                                || !page_cache_url_allowed(ctx, &mirror.url)
                            {
                                if let Some(rev) = revision {
                                    let _ =
                                        ctx.page_cache.evict_if_matches_async(gen, key, rev).await;
                                }
                                return Ok(page);
                            }
                            ctx.page_cache
                                .commit_or_evict_async(
                                    gen,
                                    key.clone(),
                                    revision.map(|rev| (key, rev)),
                                    crate::policy::PageCacheStoreInput {
                                        request_url: mirror.url.to_string(),
                                        final_url: mirror.url.to_string(),
                                        extract_base_url: None,
                                        navigational_links: (self_request && cache_html)
                                            .then(|| cache_navigation(&page.navigational_links)),
                                        status_code: 200,
                                        content_type: mirror.content_type,
                                        strategy: "markdown_negotiated".into(),
                                        content_outcome: ContentOutcome::Complete,
                                        body: &page.body,
                                    },
                                    if self_request {
                                        &combined
                                    } else {
                                        &mirror.cache_evidence
                                    },
                                    now_unix_secs(),
                                    digest,
                                    if self_request && cache_html {
                                        page.mirror_metadata.clone()
                                    } else {
                                        None
                                    },
                                )
                                .await;
                        }
                    }
                    return Ok(page);
                }
                // A transient miss on an advertised representation must not
                // turn fallback HTML into a fresh negative discovery result.
                if had_advertisement {
                    fallback = Some(HttpCacheEvidence {
                        markdown_discovery_checked: false,
                        ..cache_evidence.clone()
                    });
                }
            }

            record_network_page(
                raw_body,
                fresh_digest,
                final_url,
                None,
                content_type,
                network_strategy,
                parsed_html,
                None,
                Vec::new(),
                fallback.as_ref().unwrap_or(&cache_evidence),
            )
            .await
        }
        ResponseClassification::JavaScriptShell { reason } => {
            let mut escalation_failure: Option<(&'static str, String)> = None;
            match plan.escalation {
                EscalationBackend::Cef => {
                    if let Some(t) = trace.as_deref_mut() {
                        t.escalated = true;
                        t.set_strategy("cef");
                    }
                    match try_cef_escalation(
                        ctx,
                        &site_key,
                        start,
                        &final_url,
                        effective_selector,
                        required_for,
                    )
                    .await
                    {
                        RendererEscalation::Completed(res) => return *res,
                        RendererEscalation::Unavailable(err) => return Err(err),
                        RendererEscalation::RenderFailed(err) => {
                            if is_non_fallback_render_error(&err) {
                                return Err(err);
                            }
                            crate::log::warn!(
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
                        if let Some(t) = trace.as_deref_mut() {
                            t.escalated = true;
                            t.set_strategy("cdp");
                        }
                        match try_cdp_escalation(
                            ctx,
                            cdp,
                            &site_key,
                            start,
                            &final_url,
                            effective_selector,
                        )
                        .await
                        {
                            RendererEscalation::Completed(res) => return *res,
                            RendererEscalation::Unavailable(err) => return Err(err),
                            RendererEscalation::RenderFailed(err) => {
                                if is_non_fallback_render_error(&err) {
                                    return Err(err);
                                }
                                crate::log::warn!(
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
                cache_evidence: Some(cache_evidence),
                body: raw_body,
                body_is_utf8: false,
                acquired_sha256: fresh_digest
                    .map(|digest| verify_acquired_digest(digest, expected_sha256))
                    .transpose()?,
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
                capture_meta: Default::default(),
                pending_pdf_cache: None,
                mirror_metadata: None,
                navigational_links: Vec::new(),
            })
        }
        ResponseClassification::Blocked { status, reason } => {
            if !reason.allows_browser_fallback() {
                let detail = match reason {
                    BlockReason::CookieWall => "cookies required",
                    BlockReason::LoginWall => "sign-in required",
                    _ => reason.as_str(),
                };
                return Err(FetchError::Blocked {
                    url: final_url,
                    status,
                    reason,
                    detail: format_block_detail(detail, &diagnostics),
                });
            }
            let render_failure = |backend: &str, err: FetchError| FetchError::Blocked {
                url: final_url.clone(),
                status,
                reason,
                detail: format_block_detail(
                    &format!("network blocked and {backend} escalation failed: {err}"),
                    &diagnostics,
                ),
            };
            match plan.escalation {
                EscalationBackend::Cef => {
                    if let Some(t) = trace.as_deref_mut() {
                        t.escalated = true;
                        t.set_strategy("cef");
                    }
                    match try_cef_escalation(
                        ctx,
                        &site_key,
                        start,
                        &final_url,
                        effective_selector,
                        required_for,
                    )
                    .await
                    {
                        RendererEscalation::Completed(res) => return *res,
                        RendererEscalation::Unavailable(err) => return Err(err),
                        RendererEscalation::RenderFailed(err) => {
                            return Err(render_failure("CEF", err));
                        }
                    }
                }
                EscalationBackend::Cdp => {
                    if let Some(cdp) = cdp_renderer.as_deref() {
                        if let Some(t) = trace {
                            t.escalated = true;
                            t.set_strategy("cdp");
                        }
                        match try_cdp_escalation(
                            ctx,
                            cdp,
                            &site_key,
                            start,
                            &final_url,
                            effective_selector,
                        )
                        .await
                        {
                            RendererEscalation::Completed(res) => return *res,
                            RendererEscalation::Unavailable(err) => return Err(err),
                            RendererEscalation::RenderFailed(err) => {
                                return Err(render_failure("CDP", err));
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
        other @ (ResponseClassification::RateLimited { .. }
        | ResponseClassification::Challenge { .. }
        | ResponseClassification::HttpError { .. }) => {
            Err(classification_error(final_url, other, &diagnostics)
                .expect("terminal classification always yields FetchError"))
        }
    }
}
