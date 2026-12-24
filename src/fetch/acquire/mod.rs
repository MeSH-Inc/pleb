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
pub(super) use source::{
    acquire_raw_source, try_fetch_feed_rewrite, try_fetch_raw_source, RawSourceRequest,
};

use cache::{
    cache_navigation, cached_entry_to_acquired_page, can_admit_final_urls, check_cached_robots,
    html_covers_markdown, maybe_store_daemon_digest, page_cache_url_allowed,
    revalidate_cached_page, try_daemon_digest_lookup, CacheLookupContext,
};
use escalation::{
    acquire_via_cdp, format_block_detail, is_non_fallback_render_error, render_cef_checked,
    try_cdp_escalation, try_cef_escalation, try_network_error_browser_escalation, CdpAcquireParams,
    RendererEscalation,
};
use source::{try_fetch_markdown_mirror, MirrorDiscoveryRequest};

use std::sync::Arc;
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
use crate::policy::page_cache::{AcceptClass, CachedPageEntry, MirrorMetadata, PageCacheLookup};
use crate::policy::{
    classify_response_with_headers, is_markdown_content_type, parse_markdown_link_header,
    parse_retry_after_secs, plan_strategy, BlockReason, EscalationBackend, PageCacheKey,
    PrimaryTransport, RenderMode, ResponseClassification, SiteCache, SourceMode, StrategyPlan,
};
use crate::transport::cdp::CdpRenderer;
use crate::transport::{
    is_retryable_network_error, transport_error_kind, DiagnosticHeaders, HttpResponse,
    RequestHeaderOptions, TransportClient, TransportErrorKind,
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

pub(super) struct AcquisitionGet<'a> {
    pub(super) timeout: Duration,
    pub(super) max_bytes: usize,
    pub(super) options: &'a RequestHeaderOptions,
    pub(super) authorized_origin: Option<&'a CanonicalOrigin>,
    pub(super) mode: AcquisitionMode<'a>,
}

pub(super) async fn execute_acquisition_get(
    ctx: &RuntimeContext,
    client: &crate::transport::TransportClient,
    url: &str,
    get: AcquisitionGet<'_>,
) -> anyhow::Result<crate::transport::HttpResponse> {
    let AcquisitionGet {
        timeout,
        max_bytes,
        options,
        authorized_origin,
        mode,
    } = get;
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

    let mut headers = capture_request_headers(options);
    let origin = super::parse_http_url(url)?;
    headers.named_host = headers
        .named_host
        .or_else(|| origin.host_str().map(str::to_string));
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
        named_host: options.named_host.clone(),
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
    if req.public_only {
        ensure_public_only_url(req.parsed)?;
    }
    let host = req
        .parsed
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?;
    let lookup_ctx = CacheLookupContext::derive(ctx, &req)?;
    let mut page = acquire_page_inner(ctx, &req, &lookup_ctx, host, trace).await?;
    maybe_store_daemon_digest(ctx, &req, &lookup_ctx, &mut page).await;
    Ok(page)
}

type PageCacheProbe = (PageCacheLookup, u64, Option<u64>);

struct AttemptContext<'a> {
    ctx: &'a RuntimeContext,
    req: &'a AcquireRequest<'a>,
    lookup_ctx: &'a CacheLookupContext<'a>,
    host: &'a str,
    site_key: &'a str,
}

struct ResolvedPlan {
    plan: StrategyPlan,
    cef_available: bool,
    cdp_renderer: Option<Arc<CdpRenderer>>,
    preserve_browser: bool,
}

#[derive(Default)]
struct CacheRevalidationState {
    cache_gen: Option<u64>,
    observed_revision: Option<u64>,
    stale_evict_revision: Option<u64>,
    stale_entry: Option<CachedPageEntry>,
}

impl CacheRevalidationState {
    async fn evict_stale(&self, ctx: &RuntimeContext, cache_key: Option<&str>) {
        if let (Some(gen), Some(key), Some(rev)) =
            (self.cache_gen, cache_key, self.stale_evict_revision)
        {
            let _ = ctx
                .page_cache
                .evict_if_matches_async(gen, key.to_string(), rev)
                .await;
        }
    }
}

enum CacheLookupOutcome {
    FreshHit(Box<AcquiredPage>),
    Continue(Box<CacheRevalidationState>),
}

struct HttpLoopState<'a> {
    current_url: String,
    visited_refresh: std::collections::HashSet<String>,
    http_deadline: Instant,
    hop: usize,
    effective_accept_markdown: bool,
    retried_406: bool,
    retried_429: bool,
    retried_network: bool,
    retried_unconditional: bool,
    skip_cache_admit: bool,
    fallback_used: bool,
    used_http1_fallback: bool,
    network_strategy: &'a str,
    previous_network_evidence: HttpCacheEvidence,
}

struct HttpClassifiedResponse<'a> {
    status: u16,
    final_url: String,
    content_type: Option<String>,
    link_header: Option<String>,
    diagnostics: DiagnosticHeaders,
    cache_evidence: HttpCacheEvidence,
    is_html: bool,
    raw_body: Vec<u8>,
    fresh_digest: Option<String>,
    parsed_html: Option<ParsedHtml>,
    classification: ResponseClassification,
    effective_accept_markdown: bool,
    retried_406: bool,
    skip_cache_admit: bool,
    fallback_used: bool,
    network_strategy: &'a str,
}

enum HttpAcquisitionOutcome<'a> {
    EarlyReturn(Box<std::result::Result<AcquiredPage, FetchError>>),
    Classified(Box<HttpClassifiedResponse<'a>>),
}

struct PageCommitContext<'a> {
    attempt: &'a AttemptContext<'a>,
    cache_state: &'a CacheRevalidationState,
    html_cache_evidence: &'a HttpCacheEvidence,
    status: u16,
    retried_406: bool,
    skip_cache_admit: bool,
    fallback_used: bool,
    network_strategy: &'a str,
    preserve_browser: bool,
}

struct NetworkPageCandidate<'a> {
    body: Vec<u8>,
    fresh_digest: Option<String>,
    final_url: String,
    extract_base_url: Option<url::Url>,
    content_type: Option<String>,
    strategy: &'a str,
    parsed: Option<ParsedHtml>,
    mirror_metadata: Option<MirrorMetadata>,
    navigational_links: super::NavigationLinks,
    admit_evidence: &'a HttpCacheEvidence,
}

fn page_cache_entry_compatible(entry: &CachedPageEntry, req: &AcquireRequest<'_>) -> bool {
    entry.replay_allowed(req.public_only, req.respect_robots)
        && (req.source_mode == SourceMode::Literal
            || entry.markdown_discovery_checked
            || entry.strategy == "markdown_mirror"
            || entry.strategy == "markdown_negotiated"
            || entry.strategy == "pdf")
        && (!entry.is_mirror_representation()
            || (req.source_mode != SourceMode::Literal
                && (!req.collect_links || entry.navigational_links.is_some())))
}

fn resolve_acquisition_plan(
    attempt: &AttemptContext<'_>,
    lookup: Option<&PageCacheProbe>,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<ResolvedPlan, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        site_key,
        ..
    } = *attempt;
    let evidence_capture = req.mode.is_public_capture();
    let rule = ctx.rules.get(host);
    // A learned browser preference must not preempt a fresh representation
    // for the effective Accept class. Explicit render rules still take priority.
    let fresh = matches!(
        lookup,
        Some((PageCacheLookup::Fresh(entry), _, _)) if page_cache_entry_compatible(entry, req)
    );
    let learned = (!fresh || req.no_cache)
        .then(|| ctx.site_cache.get(site_key))
        .flatten();
    let preserve_browser = req.no_cache
        && learned
            .as_ref()
            .is_some_and(|h| matches!(h.strategy.as_str(), "cef" | "cdp"));
    let cached = learned.filter(|hint| {
        !fresh
            && hint.applies_to_source(
                req.source_mode,
                lookup_ctx.accept_markdown(),
                req.no_cache,
                lookup.map(|(entry, _, _)| entry),
                &lookup_ctx.html_key,
            )
    });
    let cef_proxy = ctx.config.proxy.cef_proxy_arg();
    let cef_available =
        !evidence_capture && !req.public_only && ctx.cef.is_available() && cef_proxy.is_ok();
    let cdp_renderer = if evidence_capture || req.public_only {
        None
    } else {
        ctx.cdp_renderer()
    };
    let cdp_available = cdp_renderer.is_some();

    if req.render_mode == RenderMode::Cef {
        if let Some(t) = trace {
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
    } else if req.render_mode == RenderMode::Cdp {
        if let Some(t) = trace {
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
        || req.public_only
        || (ctx.is_authenticated() && req.render_mode != RenderMode::Cdp)
    {
        StrategyPlan {
            primary: PrimaryTransport::Cronet,
            escalation: EscalationBackend::None,
            allow_cronet_fallback: false,
        }
    } else {
        plan_strategy(
            req.render_mode,
            rule,
            cached.as_ref(),
            cef_available,
            cdp_available,
            ctx.config.prefer_cdp,
        )
    };

    Ok(ResolvedPlan {
        plan,
        cef_available,
        cdp_renderer,
        preserve_browser,
    })
}

async fn try_primary_browser_acquisition(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> Option<std::result::Result<AcquiredPage, FetchError>> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        site_key,
    } = *attempt;
    let url_str = req.parsed.as_str();
    match resolved.plan.primary {
        PrimaryTransport::Cdp => {
            if let Some(t) = trace {
                t.set_strategy("cdp");
            }
            let Some(cdp) = resolved.cdp_renderer.as_deref() else {
                return Some(Err(FetchError::CdpUnavailable(
                    "CDP renderer is not configured".to_string(),
                )));
            };
            match acquire_via_cdp(
                ctx,
                cdp,
                CdpAcquireParams {
                    site_key,
                    url: url_str,
                    wait_for_selector: lookup_ctx.effective_selector,
                    reveal: req.reveal,
                    scroll_steps: req.scroll_steps,
                    escalated: false,
                },
            )
            .await
            {
                Ok(page) => Some(Ok(page)),
                Err(err) => {
                    if req.render_mode == RenderMode::Auto
                        && matches!(err, FetchError::Timeout { .. })
                    {
                        ctx.site_cache.forget(site_key);
                    }
                    if is_non_fallback_render_error(&err) || !resolved.plan.allow_cronet_fallback {
                        return Some(Err(err));
                    }
                    crate::log::warn!(
                        "CDP render failed for {}: {}; falling back to network transport",
                        host,
                        err
                    );
                    None
                }
            }
        }
        PrimaryTransport::Cef => {
            if let Some(t) = trace {
                t.set_strategy("cef");
            }
            match render_cef_checked(
                &ctx.cef,
                url_str,
                lookup_ctx.effective_selector,
                req.reveal,
                req.scroll_steps,
                ctx.config.cef_timeout,
            )
            .await
            {
                Ok((cef_res, parsed_html)) => Some(classify_cef_result(
                    ctx,
                    url_str,
                    cef_res,
                    parsed_html,
                    false,
                )),
                Err(err) => {
                    if matches!(err, FetchError::Timeout { .. }) {
                        ctx.site_cache.forget(site_key);
                    }
                    if is_non_fallback_render_error(&err)
                        || matches!(err, FetchError::CefUnavailable(_))
                        || !resolved.plan.allow_cronet_fallback
                    {
                        return Some(Err(err));
                    }
                    crate::log::warn!(
                        "CEF render failed for {}: {}; falling back to network transport",
                        host,
                        err
                    );
                    None
                }
            }
        }
        PrimaryTransport::Cronet => None,
    }
}

async fn evaluate_page_cache_lookup(
    attempt: &AttemptContext<'_>,
    lookup: Option<PageCacheProbe>,
) -> std::result::Result<CacheLookupOutcome, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        ..
    } = *attempt;
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let probe_pin = req.expected_sha256.filter(|_| static_probe);
    let mut state = CacheRevalidationState::default();
    if let Some((lookup, gen, revision)) = lookup {
        state.observed_revision = revision;
        state.cache_gen = Some(gen);
        match lookup {
            PageCacheLookup::Fresh(entry) if page_cache_entry_compatible(&entry, req) => {
                check_cached_robots(ctx, &entry, host, req.respect_robots, req.public_only).await?;
                let entry_limit = crate::transport::effective_response_body_limit(
                    crate::transport::BodySizeLimits {
                        base: lookup_ctx.max_bytes,
                        pdf: lookup_ctx.pdf_max_body_bytes,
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
                let digest = entry.body_sha256.clone();
                return Ok(CacheLookupOutcome::FreshHit(Box::new(
                    cached_entry_to_acquired_page(entry, Some(digest), false),
                )));
            }
            PageCacheLookup::Stale(entry)
                if page_cache_entry_compatible(&entry, req)
                    && entry.supports_conditional_revalidation() =>
            {
                check_cached_robots(ctx, &entry, host, req.respect_robots, req.public_only).await?;
                if probe_pin.is_none_or(|pin| entry.body_sha256.eq_ignore_ascii_case(pin)) {
                    state.stale_evict_revision = Some(entry.revision);
                    state.stale_entry = Some(entry);
                }
            }
            // Stale `markdown_mirror` aliases, stale redirected entries, and incompatible
            // stale records must not enter ordinary conditional HTML revalidation (which
            // could store mirror bytes under the HTML key with a non-mirror strategy or
            // perpetuate a stale redirect target). Rediscover from the original request URL
            // while retaining the observed revision for CAS replacement/eviction.
            PageCacheLookup::Stale(entry) if !static_probe => {
                state.stale_evict_revision = Some(entry.revision);
            }
            PageCacheLookup::Miss if !static_probe => {
                state.stale_evict_revision = revision;
            }
            _ => {}
        }
    }
    Ok(CacheLookupOutcome::Continue(Box::new(state)))
}

async fn execute_http_hop_with_fallback<'a>(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    client: &'a TransportClient,
    remaining_now: Duration,
    mut req_opts: RequestHeaderOptions,
    state: &mut HttpLoopState<'a>,
    trace: &mut Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<std::result::Result<HttpResponse, AcquiredPage>, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        site_key,
        ..
    } = *attempt;
    let evidence_capture = req.mode.is_public_capture();
    let get = AcquisitionGet {
        timeout: remaining_now.max(Duration::from_millis(1)),
        max_bytes: lookup_ctx.max_bytes,
        options: &req_opts,
        authorized_origin: req.authorized_origin,
        mode: req.mode,
    };
    let primary_res = if state.used_http1_fallback {
        let h1_client = ctx.http1_fallback_client().map_err(FetchError::Transport)?;
        execute_acquisition_get(ctx, &h1_client, &state.current_url, get).await
    } else {
        execute_acquisition_get(ctx, client, &state.current_url, get).await
    };
    match primary_res {
        Ok(resp) => Ok(Ok(resp)),
        Err(primary_err) => {
            if is_terminal_acquisition_error(&primary_err, evidence_capture) {
                return Err(map_acquisition_error(
                    &state.current_url,
                    primary_err,
                    lookup_ctx.max_bytes,
                ));
            }
            let remaining = state
                .http_deadline
                .saturating_duration_since(Instant::now());
            if !(!state.retried_network
                && is_retryable_network_error(&primary_err)
                && remaining >= Duration::from_millis(250))
            {
                return Err(map_acquisition_error(
                    &state.current_url,
                    primary_err,
                    lookup_ctx.max_bytes,
                ));
            }
            state.retried_network = true;
            if ctx.is_authenticated() {
                crate::log::debug!(
                    "authenticated primary transport failed; trying ephemeral HTTP/1.1 fallback origin={} kind={:?}",
                    sanitize_diagnostic_origin(&state.current_url),
                    transport_error_kind(&primary_err),
                );
            } else {
                crate::log::debug!(
                    "primary transport failed with retryable network error; trying HTTP/1.1 fallback url={} error={primary_err}",
                    state.current_url,
                );
            }
            req_opts.force_http1 = true;
            let h1_res = match ctx.http1_fallback_client() {
                Ok(h1_client) => execute_acquisition_get(
                    ctx,
                    &h1_client,
                    &state.current_url,
                    AcquisitionGet {
                        timeout: remaining,
                        max_bytes: lookup_ctx.max_bytes,
                        options: &req_opts,
                        authorized_origin: req.authorized_origin,
                        mode: req.mode,
                    },
                )
                .await
                .map(|resp| (h1_client.transport_name(), resp)),
                Err(err) => Err(err),
            };
            match h1_res {
                Ok((h1_strategy, h1_resp)) => {
                    if cfg!(feature = "cronet")
                        && resolved.plan.escalation == EscalationBackend::None
                        && matches!(h1_resp.status, 403 | 503)
                    {
                        reject_probe_challenge(&h1_resp)?;
                        return Err(map_acquisition_error(
                            &state.current_url,
                            primary_err,
                            lookup_ctx.max_bytes,
                        ));
                    }
                    state.fallback_used = true;
                    state.used_http1_fallback = true;
                    state.network_strategy = h1_strategy;
                    if let Some(t) = trace.as_deref_mut() {
                        t.set_strategy(h1_strategy);
                        t.escalated = true;
                    }
                    Ok(Ok(h1_resp))
                }
                Err(h1_err) => {
                    if is_terminal_acquisition_error(&h1_err, evidence_capture) {
                        return Err(map_acquisition_error(
                            &state.current_url,
                            h1_err,
                            lookup_ctx.max_bytes,
                        ));
                    }
                    if ctx.is_authenticated() {
                        crate::log::debug!(
                            "authenticated HTTP/1.1 fallback failed origin={} kind={:?}",
                            sanitize_diagnostic_origin(&state.current_url),
                            transport_error_kind(&h1_err),
                        );
                    } else {
                        crate::log::debug!(
                            "HTTP/1.1 fallback failed after primary network error url={} error={h1_err}",
                            state.current_url,
                        );
                    }
                    if matches!(resolved.plan.escalation, EscalationBackend::Cef)
                        || (matches!(resolved.plan.escalation, EscalationBackend::Cdp)
                            && resolved.cdp_renderer.is_some())
                    {
                        if let Some(t) = trace.as_deref_mut() {
                            t.escalated = true;
                            t.set_strategy(
                                if matches!(resolved.plan.escalation, EscalationBackend::Cdp) {
                                    "cdp"
                                } else {
                                    "cef"
                                },
                            );
                        }
                    }
                    if let Some(escalated) = try_network_error_browser_escalation(
                        ctx,
                        resolved.plan.escalation,
                        resolved.cdp_renderer.as_deref(),
                        site_key,
                        &state.current_url,
                        lookup_ctx.effective_selector,
                    )
                    .await
                    {
                        return escalated.map(Err);
                    }
                    Err(map_acquisition_error(
                        &state.current_url,
                        primary_err,
                        lookup_ctx.max_bytes,
                    ))
                }
            }
        }
    }
}

async fn resolve_conditional_or_site_redirect(
    attempt: &AttemptContext<'_>,
    site: Option<&[String]>,
    current_url: &str,
    location: &str,
    previous_network_evidence: &HttpCacheEvidence,
) -> std::result::Result<String, FetchError> {
    let AttemptContext { ctx, req, host, .. } = *attempt;
    let cur_parsed = url::Url::parse(current_url).ok();
    let target = cur_parsed
        .as_ref()
        .and_then(|base| base.join(location).ok())
        .or_else(|| url::Url::parse(location).ok());
    let Some(target) = target else {
        return Err(FetchError::Transport(anyhow::Error::new(
            crate::transport::TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {location}"),
            ),
        )));
    };
    if let Some(site) = site {
        ensure_search_site(target.as_str(), site)?;
    }
    if previous_network_evidence.redirect_urls.len() >= 10
        || !crate::policy::is_safe_redirect_url(req.parsed, &target)
        || (req.public_only && ensure_public_only_url(&target).is_err())
    {
        return Err(FetchError::Transport(anyhow::Error::new(
            crate::transport::TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {target}"),
            ),
        )));
    }
    if !req.mode.is_public_capture() && req.respect_robots {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        robots_client
            .check_destination(&target, req.parsed.host_str().unwrap_or_default())
            .await
            .map_err(FetchError::Transport)?;
        if !ctx
            .robots
            .is_allowed_with_policy(&robots_client, target.as_str(), req.public_only)
            .await
        {
            return Err(FetchError::RobotsDisallowed {
                host: target.host_str().unwrap_or(host).to_string(),
                url: target.to_string(),
            });
        }
    }
    Ok(target.into())
}

async fn build_verified_pdf_page(
    attempt: &AttemptContext<'_>,
    cache_state: &CacheRevalidationState,
    preserve_browser: bool,
    state: &HttpLoopState<'_>,
    resp: HttpResponse,
    cache_evidence: HttpCacheEvidence,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        site_key,
        ..
    } = *attempt;
    let evidence_capture = req.mode.is_public_capture();
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let expected_sha256 = req.expected_sha256.filter(|_| !static_probe);
    let fresh_digest = evidence_capture.then(|| sha256_hex(&resp.body));
    let final_url = resp.final_url;
    let can_store = !evidence_capture
        && !state.retried_406
        && can_admit_final_urls(ctx, &final_url, None)
        && ctx.page_cache.can_admit_store(
            resp.status,
            ContentOutcome::Complete,
            resp.body.len(),
            &cache_evidence,
            now_unix_secs(),
        );
    if !can_store {
        cache_state
            .evict_stale(ctx, lookup_ctx.cache_key.as_deref())
            .await;
    }
    let acquired_sha256 = verify_acquired_digest(
        fresh_digest.unwrap_or_else(|| sha256_hex(&resp.body)),
        expected_sha256,
    )?;
    let pending_pdf_cache = match (lookup_ctx.cache_key.clone(), cache_state.cache_gen) {
        (Some(key_hex), Some(gen)) if can_store && !state.skip_cache_admit => {
            Some(PendingPdfCacheCommit {
                cache_gen: gen,
                key_hex,
                request_url: req.parsed.to_string(),
                stale_revision: cache_state.observed_revision,
                evidence: cache_evidence.clone(),
            })
        }
        _ => None,
    };
    if !evidence_capture && !static_probe && !preserve_browser {
        ctx.site_cache.record(site_key, state.network_strategy);
    }
    let verified_public_egress = cache_evidence.verified_public_egress;
    let history_redirect_urls = cache_evidence.redirect_urls.clone();
    Ok(AcquiredPage {
        cache_evidence: Some(cache_evidence),
        body: resp.body,
        body_is_utf8: false,
        acquired_sha256: Some(acquired_sha256),
        final_url,
        extract_base_url: None,
        status_code: resp.status,
        content_type: Some("application/pdf".to_string()),
        strategy: state.network_strategy.to_string(),
        content_outcome: ContentOutcome::Complete,
        escalated: state.fallback_used,
        cached: false,
        warning: None,
        parsed: None,
        capture_meta: Default::default(),
        pending_pdf_cache,
        mirror_metadata: None,
        navigational_links: Vec::new(),
        acquisition_source: crate::history::AcquisitionSource::Network,
        verified_public_egress,
        history_redirect_urls,
    })
}

async fn check_meta_refresh_target(
    attempt: &AttemptContext<'_>,
    final_url: &str,
    body: &str,
    diagnostics: &DiagnosticHeaders,
    parsed_html: &mut Option<ParsedHtml>,
    visited_refresh: &mut std::collections::HashSet<String>,
) -> std::result::Result<(ResponseClassification, Option<String>), FetchError> {
    let AttemptContext { ctx, req, host, .. } = *attempt;
    let cls = classify_response_with_headers(
        200,
        true,
        Some(req.parsed.as_str()),
        Some(final_url),
        body,
        diagnostics,
        parsed_html,
    );
    if let ResponseClassification::Challenge {
        status,
        block_reason,
        reason,
    } = cls
    {
        return Err(FetchError::Challenge {
            url: final_url.to_string(),
            status,
            block_reason,
            reason,
        });
    }
    let page_url = url::Url::parse(final_url).unwrap_or_else(|_| req.parsed.clone());
    let refresh_target = match parsed_html
        .get_or_insert_with(|| ParsedHtml::parse(body))
        .inspect_meta_refresh(&page_url)
    {
        Some(Ok(url)) => Some(url),
        Some(Err(())) => {
            return Err(FetchError::InvalidUrl(
                "meta-refresh redirect URL must not contain userinfo credentials".to_string(),
            ));
        }
        None => None,
    };
    let Some(next_url) = refresh_target else {
        return Ok((cls, None));
    };
    if req.public_only && ensure_public_only_url(&next_url).is_err() {
        return Err(FetchError::Transport(anyhow::Error::new(
            crate::transport::TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "blocked non-public meta-refresh redirect",
            ),
        )));
    }
    let blocked_auth_pivot = if let Some(auth_origin) = req.authorized_origin {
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
    if blocked_auth_pivot {
        return Ok((cls, None));
    }
    let next_str = next_url.to_string();
    if !visited_refresh.insert(next_str.clone()) {
        return Ok((cls, None));
    }
    if !req.mode.is_public_capture() && req.respect_robots {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        robots_client
            .check_destination(&next_url, req.parsed.host_str().unwrap_or_default())
            .await
            .map_err(FetchError::Transport)?;
        if !ctx
            .robots
            .is_allowed_with_policy(&robots_client, &next_str, req.public_only)
            .await
        {
            return Err(FetchError::RobotsDisallowed {
                host: next_url.host_str().unwrap_or(host).to_string(),
                url: next_str,
            });
        }
    }
    Ok((cls, Some(next_str)))
}

async fn run_http_acquisition_loop<'a>(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    cache_state: &mut CacheRevalidationState,
    client: &'a TransportClient,
    fallback_used: bool,
    trace: &mut Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<HttpAcquisitionOutcome<'a>, FetchError> {
    const MAX_META_REFRESH_HOPS: usize = 3;
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        ..
    } = *attempt;
    let url_str = req.parsed.as_str();
    let evidence_capture = req.mode.is_public_capture();
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let site = match req.mode {
        AcquisitionMode::ScopedSearch(site) => Some(site),
        _ => None,
    };
    let probe_pin = req.expected_sha256.filter(|_| static_probe);
    let expected_sha256 = req.expected_sha256.filter(|_| !static_probe);
    let network_strategy = if req.public_only {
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
    let current_url = cache_state
        .stale_entry
        .as_ref()
        .map(|e| e.final_url.clone())
        .unwrap_or_else(|| url_str.to_string());
    let mut state = HttpLoopState {
        visited_refresh: std::collections::HashSet::from([current_url.clone()]),
        current_url,
        http_deadline: Instant::now() + ctx.config.timeout,
        hop: 0,
        effective_accept_markdown: lookup_ctx.accept_markdown(),
        retried_406: false,
        retried_429: false,
        retried_network: false,
        retried_unconditional: false,
        skip_cache_admit: false,
        fallback_used,
        used_http1_fallback: false,
        network_strategy,
        previous_network_evidence: HttpCacheEvidence {
            verified_public_egress: req.public_only,
            redirect_urls: cache_state
                .stale_entry
                .as_ref()
                .map(|e| e.redirect_urls.clone())
                .unwrap_or_default(),
            cache_evidence_complete: true,
            ..Default::default()
        },
    };

    loop {
        // Check the next hop before issuing any request. Includes HTML
        // refreshes as well as HTTP redirects and the initial destination.
        if let Some(site) = site {
            ensure_search_site(&state.current_url, site)?;
        }
        let remaining_now = state
            .http_deadline
            .saturating_duration_since(Instant::now());
        if remaining_now.is_zero() {
            return Err(FetchError::Timeout {
                url: state.current_url,
                detail: format!("request timed out after {:?}", ctx.config.timeout),
            });
        }
        if let Ok(cur_parsed) = url::Url::parse(&state.current_url) {
            if req.public_only {
                ensure_public_only_url(&cur_parsed)?;
            }
            if !cur_parsed.username().is_empty() || cur_parsed.password().is_some() {
                state
                    .previous_network_evidence
                    .record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
            }
            if !evidence_capture
                && ctx
                    .web_bot_auth_signer_for_url(&cur_parsed)
                    .map_err(FetchError::Transport)?
                    .is_some()
            {
                state
                    .previous_network_evidence
                    .record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
            }
        }
        let send_validators = state.hop == 0
            && !state.retried_unconditional
            && cache_state
                .stale_entry
                .as_ref()
                .is_some_and(|e| e.final_url == state.current_url);
        let req_opts = RequestHeaderOptions {
            accept_markdown: state.effective_accept_markdown,
            stateless_anonymous: lookup_ctx.cache_eligible,
            public_only: req.public_only,
            named_host: req.parsed.host_str().map(str::to_string),
            force_http1: state.used_http1_fallback,
            disable_redirects: send_validators || site.is_some(),
            pdf_max_body_bytes: lookup_ctx.pdf_max_body_bytes,
            if_none_match: send_validators
                .then(|| {
                    cache_state
                        .stale_entry
                        .as_ref()
                        .and_then(|e| e.etag.clone())
                })
                .flatten(),
            if_modified_since: send_validators
                .then(|| {
                    cache_state
                        .stale_entry
                        .as_ref()
                        .and_then(|e| e.last_modified.clone())
                })
                .flatten(),
            ..Default::default()
        };
        let resp = match execute_http_hop_with_fallback(
            attempt,
            resolved,
            client,
            remaining_now,
            req_opts,
            &mut state,
            trace,
        )
        .await?
        {
            Ok(resp) => resp,
            Err(escalated_page) => {
                return Ok(HttpAcquisitionOutcome::EarlyReturn(Box::new(Ok(
                    escalated_page,
                ))));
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
        cache_evidence.markdown_discovery_checked = req.source_mode != SourceMode::Literal;
        cache_evidence.merge_hop(&state.previous_network_evidence);
        state.previous_network_evidence = cache_evidence.clone();

        if (send_validators || site.is_some()) && matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = location_header.as_deref() {
                let next_url = resolve_conditional_or_site_redirect(
                    attempt,
                    site,
                    &state.current_url,
                    loc,
                    &state.previous_network_evidence,
                )
                .await?;
                state
                    .previous_network_evidence
                    .redirect_urls
                    .push(next_url.clone());
                state.retried_unconditional = true;
                state.current_url = next_url;
                continue;
            }
        }

        if status == 304 && send_validators {
            if final_url == state.current_url {
                if let (Some(stale), Some(key_hex), Some(gen)) = (
                    cache_state.stale_entry.take(),
                    lookup_ctx.cache_key.as_ref(),
                    cache_state.cache_gen,
                ) {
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
                                base: lookup_ctx.max_bytes,
                                pdf: lookup_ctx.pdf_max_body_bytes,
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
                        return Ok(HttpAcquisitionOutcome::EarlyReturn(Box::new(Ok(
                            cached_entry_to_acquired_page(refreshed, Some(digest), true),
                        ))));
                    }
                }
            }
            // 304 lost a revision/eviction race or changed URI: retry unconditionally
            // and skip cache admission so the retry cannot overwrite a newer record or
            // resurrect an evicted entry.
            state.skip_cache_admit = true;
            state.retried_unconditional = true;
            state.current_url = url_str.to_string();
            continue;
        }

        if !evidence_capture && req.respect_robots && final_url != url_str {
            let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
            if !ctx
                .robots
                .is_allowed_with_policy(&robots_client, &final_url, req.public_only)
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
        let sniffed_html = extract::has_positive_html_prefix(&resp.body, content_type.as_deref());
        let is_html = resp.is_html() || sniffed_html;
        cache_evidence.markdown_discovery_checked |= !is_html;

        if status == 406 && state.effective_accept_markdown && !state.retried_406 {
            state.effective_accept_markdown = false;
            state.retried_406 = true;
            state.retried_unconditional = true;
            continue;
        }
        if status == 429 && !state.retried_429 {
            reject_probe_challenge(&resp)?;
            if let Some(secs) = parse_retry_after_secs(diagnostics.retry_after.as_deref()) {
                if secs <= 5 {
                    let wait = if secs == 0 {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_secs(secs)
                    };
                    if state
                        .http_deadline
                        .saturating_duration_since(Instant::now())
                        > wait
                    {
                        tokio::time::sleep(wait).await;
                        state.retried_429 = true;
                        continue;
                    }
                }
            }
        }

        if status < 400 && status != 206 {
            let final_path = url::Url::parse(&final_url)
                .map(|url| url.path().to_owned())
                .unwrap_or_else(|_| req.parsed.path().to_owned());
            let verified_pdf = !sniffed_html
                && extract::is_verified_pdf_payload(
                    content_type.as_deref(),
                    &final_path,
                    &resp.body,
                );
            if evidence_capture && !verified_pdf && resp.body.len() > lookup_ctx.max_bytes {
                return Err(FetchError::ResponseTooLarge {
                    url: final_url,
                    limit_bytes: lookup_ctx.max_bytes,
                });
            }
            if sniffed_html && !declared_html && !evidence_capture {
                content_type = Some(extract::html_content_type(content_type.as_deref()));
            }
            if verified_pdf {
                let page = build_verified_pdf_page(
                    attempt,
                    cache_state,
                    resolved.preserve_browser,
                    &state,
                    resp,
                    cache_evidence,
                )
                .await?;
                return Ok(HttpAcquisitionOutcome::EarlyReturn(Box::new(Ok(page))));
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

        let fresh_digest = evidence_capture.then(|| sha256_hex(&resp.body));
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
            && state.hop < MAX_META_REFRESH_HOPS
            && extract::dom::may_contain_meta_refresh(&body)
        {
            let (cls, next_refresh) = check_meta_refresh_target(
                attempt,
                &final_url,
                &body,
                &diagnostics,
                &mut parsed_html,
                &mut state.visited_refresh,
            )
            .await?;
            if let Some(next_str) = next_refresh {
                state
                    .previous_network_evidence
                    .redirect_urls
                    .push(next_str.clone());
                state.current_url = next_str;
                state.hop += 1;
                continue;
            }
            cached_classification = Some(cls);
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

        return Ok(HttpAcquisitionOutcome::Classified(Box::new(
            HttpClassifiedResponse {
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
                effective_accept_markdown: state.effective_accept_markdown,
                retried_406: state.retried_406,
                skip_cache_admit: state.skip_cache_admit,
                fallback_used: state.fallback_used,
                network_strategy: state.network_strategy,
            },
        )));
    }
}

async fn finalize_network_page(
    commit: &PageCommitContext<'_>,
    page: NetworkPageCandidate<'_>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        site_key,
        ..
    } = *commit.attempt;
    let evidence_capture = req.mode.is_public_capture();
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let probe_pin = req.expected_sha256.filter(|_| static_probe);
    let expected_sha256 = req.expected_sha256.filter(|_| !static_probe);
    let now = now_unix_secs();
    let can_store = !evidence_capture
        && (page.strategy != "markdown_mirror"
            || html_covers_markdown(commit.html_cache_evidence, page.admit_evidence, now))
        && !commit.retried_406
        && can_admit_final_urls(ctx, &page.final_url, page.extract_base_url.as_ref())
        && ctx.page_cache.can_admit_store(
            commit.status,
            ContentOutcome::Complete,
            page.body.len(),
            page.admit_evidence,
            now,
        );
    if !can_store {
        commit
            .cache_state
            .evict_stale(ctx, lookup_ctx.cache_key.as_deref())
            .await;
    }
    let acquired_sha256 = verify_acquired_digest(
        page.fresh_digest.unwrap_or_else(|| sha256_hex(&page.body)),
        expected_sha256,
    )?;
    // Self-negotiation uses only the independent Markdown key below.
    // Never alias that response to the initial HTML Accept class.
    let negotiated_after_html =
        page.strategy == "markdown_negotiated" && page.mirror_metadata.is_some();
    if can_store
        && !commit.skip_cache_admit
        && !negotiated_after_html
        && probe_pin.is_none_or(|pin| acquired_sha256.eq_ignore_ascii_case(pin))
    {
        if let (Some(key_hex), Some(gen)) =
            (lookup_ctx.cache_key.as_ref(), commit.cache_state.cache_gen)
        {
            let stale = lookup_ctx
                .cache_key
                .clone()
                .zip(commit.cache_state.observed_revision);
            ctx.page_cache
                .commit_or_evict_async(
                    gen,
                    key_hex.clone(),
                    stale,
                    crate::policy::PageCacheStoreInput {
                        request_url: req.parsed.to_string(),
                        final_url: page.final_url.clone(),
                        extract_base_url: page.extract_base_url.as_ref().map(|u| u.to_string()),
                        navigational_links: (page.strategy == "markdown_mirror")
                            .then(|| cache_navigation(&page.navigational_links)),
                        status_code: commit.status,
                        content_type: page.content_type.clone(),
                        strategy: page.strategy.to_string(),
                        content_outcome: ContentOutcome::Complete,
                        body: &page.body,
                    },
                    page.admit_evidence,
                    now,
                    &acquired_sha256,
                    page.mirror_metadata.clone(),
                )
                .await;
        }
    }
    if !evidence_capture && !static_probe && !commit.preserve_browser {
        ctx.site_cache.record(site_key, commit.network_strategy);
    }
    let verified_public_egress = page.admit_evidence.verified_public_egress;
    let history_redirect_urls = page.admit_evidence.redirect_urls.clone();
    Ok(AcquiredPage {
        cache_evidence: Some(page.admit_evidence.clone()),
        body: page.body,
        body_is_utf8: false,
        acquired_sha256: Some(acquired_sha256),
        final_url: page.final_url,
        extract_base_url: page.extract_base_url,
        status_code: commit.status,
        content_type: page.content_type,
        strategy: page.strategy.to_string(),
        content_outcome: ContentOutcome::Complete,
        escalated: commit.fallback_used,
        cached: false,
        warning: None,
        parsed: page.parsed,
        capture_meta: Default::default(),
        pending_pdf_cache: None,
        mirror_metadata: page.mirror_metadata,
        navigational_links: page.navigational_links,
        acquisition_source: crate::history::AcquisitionSource::Network,
        verified_public_egress,
        history_redirect_urls,
    })
}

fn parse_decoded_html(raw: &[u8], ct: Option<&str>) -> ParsedHtml {
    ParsedHtml::parse(&extract::decode_text_bytes_cow(raw, ct))
}

async fn try_resolve_markdown_mirror_page(
    commit: &PageCommitContext<'_>,
    client: &TransportClient,
    response: &mut HttpClassifiedResponse<'_>,
    advertised: Option<url::Url>,
    already_negotiated: bool,
) -> std::result::Result<Option<AcquiredPage>, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        ..
    } = *commit.attempt;
    let Some(mirror) = try_fetch_markdown_mirror(
        ctx,
        client,
        MirrorDiscoveryRequest {
            requested: req.parsed,
            final_url: &response.final_url,
            advertised,
            already_negotiated,
            source_mode: req.source_mode,
            respect_robots: req.respect_robots,
            max_bytes: lookup_ctx.max_bytes,
            authorized_origin: req.authorized_origin,
            stateless_anonymous: lookup_ctx.cache_eligible,
            public_only: req.public_only,
            mode: req.mode,
        },
    )
    .await?
    else {
        return Ok(None);
    };

    let nav_base = url::Url::parse(&response.final_url).unwrap_or_else(|_| req.parsed.clone());
    let mut nav_bytes = 0;
    let html = response.parsed_html.get_or_insert_with(|| {
        parse_decoded_html(&response.raw_body, response.content_type.as_deref())
    });
    let meta = html.document_metadata();
    let metadata = MirrorMetadata {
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
    combined.merge_hop(commit.html_cache_evidence);
    let cache_html = html_covers_markdown(commit.html_cache_evidence, &combined, now_unix_secs());
    let mut page = finalize_network_page(
        commit,
        NetworkPageCandidate {
            body: mirror.body,
            fresh_digest: mirror.fresh_digest,
            final_url: response.final_url.clone(),
            extract_base_url: Some(mirror.url.clone()),
            content_type: mirror
                .content_type
                .clone()
                .or_else(|| Some("text/markdown".to_string())),
            strategy: if self_request {
                "markdown_negotiated"
            } else {
                "markdown_mirror"
            },
            parsed: None,
            mirror_metadata: Some(metadata),
            navigational_links: nav_links,
            admit_evidence: &combined,
        },
    )
    .await?;
    page.cached = mirror.cached;
    if let (Some((key, gen, revision)), Some(digest)) =
        (mirror.lookup, page.acquired_sha256.as_deref())
    {
        if !commit.skip_cache_admit && (self_request || mirror.url != *req.parsed) {
            if PageCacheKey::build(&mirror.url, AcceptClass::MarkdownNegotiate).key_hex() != key
                || !page_cache_url_allowed(ctx, &mirror.url)
            {
                if let Some(rev) = revision {
                    let _ = ctx.page_cache.evict_if_matches_async(gen, key, rev).await;
                }
                return Ok(Some(page));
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
    Ok(Some(page))
}

async fn handle_js_shell_escalation(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    reason: String,
    required_for: Option<&str>,
    response: HttpClassifiedResponse<'_>,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        site_key,
    } = *attempt;
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let expected_sha256 = req.expected_sha256.filter(|_| !static_probe);
    let mut escalation_failure: Option<(&'static str, String)> = None;
    match resolved.plan.escalation {
        EscalationBackend::Cef => {
            if let Some(t) = trace {
                t.escalated = true;
                t.set_strategy("cef");
            }
            match try_cef_escalation(
                ctx,
                site_key,
                &response.final_url,
                lookup_ctx.effective_selector,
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
            if let Some(cdp) = resolved.cdp_renderer.as_deref() {
                if let Some(t) = trace {
                    t.escalated = true;
                    t.set_strategy("cdp");
                }
                match try_cdp_escalation(
                    ctx,
                    cdp,
                    site_key,
                    &response.final_url,
                    lookup_ctx.effective_selector,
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
        None if req.render_mode == RenderMode::Cronet => format!(
            "JavaScript shell detected ({reason}) but --render cronet disabled browser escalation; returning unrendered HTML"
        ),
        None if !resolved.cef_available && resolved.cdp_renderer.is_none() => format!(
            "JavaScript shell detected ({reason}) but no browser renderer (CEF or CDP) is available; install CEF ({}) or pass --cdp-url",
            crate::transport::cef::rebuild_command_hint()
        ),
        None => format!(
            "JavaScript shell detected ({reason}) and browser escalation was skipped; returning unrendered HTML"
        ),
    });
    let verified_public_egress = response.cache_evidence.verified_public_egress;
    let history_redirect_urls = response.cache_evidence.redirect_urls.clone();
    Ok(AcquiredPage {
        cache_evidence: Some(response.cache_evidence),
        body: response.raw_body,
        body_is_utf8: false,
        acquired_sha256: response
            .fresh_digest
            .map(|digest| verify_acquired_digest(digest, expected_sha256))
            .transpose()?,
        final_url: response.final_url,
        extract_base_url: None,
        status_code: response.status,
        content_type: response.content_type,
        strategy: response.network_strategy.to_string(),
        content_outcome: ContentOutcome::IncompleteShell,
        escalated: response.fallback_used,
        cached: false,
        warning,
        parsed: response.parsed_html,
        capture_meta: Default::default(),
        pending_pdf_cache: None,
        mirror_metadata: None,
        navigational_links: Vec::new(),
        acquisition_source: crate::history::AcquisitionSource::Network,
        verified_public_egress,
        history_redirect_urls,
    })
}

async fn handle_blocked_escalation(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    status: u16,
    reason: BlockReason,
    required_for: Option<&str>,
    response: HttpClassifiedResponse<'_>,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        site_key,
        ..
    } = *attempt;
    if !reason.allows_browser_fallback() {
        let detail = match reason {
            BlockReason::CookieWall => "cookies required",
            BlockReason::LoginWall => "sign-in required",
            _ => reason.as_str(),
        };
        return Err(FetchError::Blocked {
            url: response.final_url,
            status,
            reason,
            detail: format_block_detail(detail, &response.diagnostics),
        });
    }
    let render_failure = |backend: &str, err: FetchError| FetchError::Blocked {
        url: response.final_url.clone(),
        status,
        reason,
        detail: format_block_detail(
            &format!("network blocked and {backend} escalation failed: {err}"),
            &response.diagnostics,
        ),
    };
    match resolved.plan.escalation {
        EscalationBackend::Cef => {
            if let Some(t) = trace {
                t.escalated = true;
                t.set_strategy("cef");
            }
            match try_cef_escalation(
                ctx,
                site_key,
                &response.final_url,
                lookup_ctx.effective_selector,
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
            if let Some(cdp) = resolved.cdp_renderer.as_deref() {
                if let Some(t) = trace {
                    t.escalated = true;
                    t.set_strategy("cdp");
                }
                match try_cdp_escalation(
                    ctx,
                    cdp,
                    site_key,
                    &response.final_url,
                    lookup_ctx.effective_selector,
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
    let base = if !resolved.cef_available
        && resolved.cdp_renderer.is_none()
        && req.render_mode != RenderMode::Cronet
    {
        format!(
            "site blocked the request and no browser renderer (CEF or CDP) is available; install CEF ({}) or pass --cdp-url",
            crate::transport::cef::rebuild_command_hint()
        )
    } else {
        "site blocked the request".to_string()
    };
    Err(FetchError::Blocked {
        url: response.final_url,
        status,
        reason,
        detail: format_block_detail(&base, &response.diagnostics),
    })
}

async fn dispatch_classified_response(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    cache_state: &CacheRevalidationState,
    client: &TransportClient,
    mut response: HttpClassifiedResponse<'_>,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AttemptContext {
        req, lookup_ctx, ..
    } = *attempt;
    // Only an organic shell/block with a checked, absent alternate can
    // suppress future discovery. A transport failure has no HTML evidence.
    let required_for = if req.source_mode == SourceMode::Auto
        && response.is_html
        && resolved.plan.escalation == EscalationBackend::Cef
        && matches!(
            response.classification,
            ResponseClassification::JavaScriptShell { .. } | ResponseClassification::Blocked { .. }
        ) {
        let base = url::Url::parse(&response.final_url).unwrap_or_else(|_| req.parsed.clone());
        let advertised = response
            .link_header
            .as_deref()
            .and_then(|h| parse_markdown_link_header(h, &base))
            .or_else(|| {
                response
                    .parsed_html
                    .get_or_insert_with(|| {
                        parse_decoded_html(&response.raw_body, response.content_type.as_deref())
                    })
                    .markdown_advertisement(&base, true)
            });
        advertised.is_none().then_some(lookup_ctx.html_key.as_str())
    } else {
        None
    };

    let classification = response.classification.clone();
    match classification {
        ResponseClassification::Ok => {
            let html_cache_evidence = response.cache_evidence.clone();
            let commit = PageCommitContext {
                attempt,
                cache_state,
                html_cache_evidence: &html_cache_evidence,
                status: response.status,
                retried_406: response.retried_406,
                skip_cache_admit: response.skip_cache_admit,
                fallback_used: response.fallback_used,
                network_strategy: response.network_strategy,
                preserve_browser: resolved.preserve_browser,
            };
            if response.effective_accept_markdown
                && !response.is_html
                && response.status < 400
                && is_markdown_content_type(response.content_type.as_deref())
            {
                return finalize_network_page(
                    &commit,
                    NetworkPageCandidate {
                        body: response.raw_body,
                        fresh_digest: response.fresh_digest,
                        final_url: response.final_url,
                        extract_base_url: None,
                        content_type: response.content_type,
                        strategy: "markdown_negotiated",
                        parsed: None,
                        mirror_metadata: None,
                        navigational_links: Vec::new(),
                        admit_evidence: &html_cache_evidence,
                    },
                )
                .await;
            }

            let mut fallback = None;
            if req.source_mode != SourceMode::Literal && response.status == 200 && response.is_html
            {
                let already_negotiated = response.effective_accept_markdown
                    || response.retried_406
                    || is_markdown_content_type(response.content_type.as_deref());
                let base =
                    url::Url::parse(&response.final_url).unwrap_or_else(|_| req.parsed.clone());
                let advertised = response
                    .link_header
                    .as_deref()
                    .and_then(|h| parse_markdown_link_header(h, &base))
                    .or_else(|| {
                        response
                            .parsed_html
                            .get_or_insert_with(|| {
                                parse_decoded_html(
                                    &response.raw_body,
                                    response.content_type.as_deref(),
                                )
                            })
                            .markdown_advertisement(
                                &base,
                                !already_negotiated && req.source_mode == SourceMode::Auto,
                            )
                    });
                let had_advertisement = advertised.is_some();
                if let Some(page) = try_resolve_markdown_mirror_page(
                    &commit,
                    client,
                    &mut response,
                    advertised,
                    already_negotiated,
                )
                .await?
                {
                    return Ok(page);
                }
                // A transient miss on an advertised representation must not
                // turn fallback HTML into a fresh negative discovery result.
                if had_advertisement {
                    fallback = Some(HttpCacheEvidence {
                        markdown_discovery_checked: false,
                        ..html_cache_evidence.clone()
                    });
                }
            }

            finalize_network_page(
                &commit,
                NetworkPageCandidate {
                    body: response.raw_body,
                    fresh_digest: response.fresh_digest,
                    final_url: response.final_url,
                    extract_base_url: None,
                    content_type: response.content_type,
                    strategy: response.network_strategy,
                    parsed: response.parsed_html,
                    mirror_metadata: None,
                    navigational_links: Vec::new(),
                    admit_evidence: fallback.as_ref().unwrap_or(&html_cache_evidence),
                },
            )
            .await
        }
        ResponseClassification::JavaScriptShell { reason } => {
            handle_js_shell_escalation(attempt, resolved, reason, required_for, response, trace)
                .await
        }
        ResponseClassification::Blocked { status, reason } => {
            handle_blocked_escalation(
                attempt,
                resolved,
                status,
                reason,
                required_for,
                response,
                trace,
            )
            .await
        }
        other @ (ResponseClassification::RateLimited { .. }
        | ResponseClassification::Challenge { .. }
        | ResponseClassification::HttpError { .. }) => {
            Err(
                classification_error(response.final_url, other, &response.diagnostics)
                    .expect("terminal classification always yields FetchError"),
            )
        }
    }
}

async fn acquire_page_inner(
    ctx: &RuntimeContext,
    req: &AcquireRequest<'_>,
    lookup_ctx: &CacheLookupContext<'_>,
    host: &str,
    mut trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let site_key = SiteCache::key(req.parsed);
    let attempt = AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        site_key: &site_key,
    };
    let lookup = match lookup_ctx.cache_key.as_ref() {
        Some(key) => Some(
            ctx.page_cache
                .lookup_for_acquisition_async(key.clone(), now_unix_secs())
                .await,
        ),
        None => None,
    };
    let fresh = matches!(
        &lookup,
        Some((PageCacheLookup::Fresh(entry), _, _)) if page_cache_entry_compatible(entry, req)
    );
    let resolved = resolve_acquisition_plan(&attempt, lookup.as_ref(), trace.as_deref_mut())?;

    if !fresh {
        if let Some(page) = try_daemon_digest_lookup(ctx, req, lookup_ctx, host).await? {
            return Ok(page);
        }
    }

    let fallback_used = if resolved.plan.primary != PrimaryTransport::Cronet {
        if let Some(result) =
            try_primary_browser_acquisition(&attempt, &resolved, trace.as_deref_mut()).await
        {
            return result;
        }
        true
    } else {
        false
    };

    let mut cache_state = match evaluate_page_cache_lookup(&attempt, lookup).await? {
        CacheLookupOutcome::FreshHit(page) => return Ok(*page),
        CacheLookupOutcome::Continue(state) => *state,
    };

    let lazy_client;
    let client = match req.override_client {
        Some(c) => c,
        None => {
            lazy_client = ctx.client().map_err(FetchError::Transport)?;
            &lazy_client
        }
    };

    let response = match run_http_acquisition_loop(
        &attempt,
        &resolved,
        &mut cache_state,
        client,
        fallback_used,
        &mut trace,
    )
    .await?
    {
        HttpAcquisitionOutcome::EarlyReturn(result) => return *result,
        HttpAcquisitionOutcome::Classified(resp) => *resp,
    };

    dispatch_classified_response(&attempt, &resolved, &cache_state, client, response, trace).await
}
