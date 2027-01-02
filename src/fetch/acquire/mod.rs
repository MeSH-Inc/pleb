mod cache;
mod escalation;
#[cfg(test)]
mod evidence_tests;
mod source;

pub(super) use escalation::{
    classify_cdp_attach_result, classify_cef_result, is_non_fallback_render_error, map_cdp_error,
    map_transport_error,
};
#[cfg(test)]
pub(super) use escalation::{is_non_retryable_cef_error, map_cef_error};
pub(super) use source::{
    acquire_raw_source, try_fetch_feed_rewrite, try_fetch_raw_source, RawSourceRequest,
};

use cache::{
    address_entry_as, build_shared_in_flight_page, cache_navigation, cached_entry_to_acquired_page,
    can_admit_final_urls, check_cached_robots, ensure_entry_within_limit,
    evaluate_revalidation_transition, evict_cache_observation, html_covers_markdown,
    in_flight_coalesce_key, maybe_store_daemon_digest, page_cache_url_allowed,
    shared_in_flight_to_acquired_page, try_daemon_digest_lookup, CacheLookupContext,
    CacheRevalidationState, RevalidationCheck, RevalidationTransition,
};
use escalation::{
    acquire_via_cdp, format_block_detail, opened_pdf_elsewhere, opened_pdf_url, render_cef_checked,
    same_document, try_browser_escalation, BrowserEscalationRequest, CdpAcquireParams,
    RendererEscalation,
};
use source::{try_fetch_markdown_mirror, MirrorDiscoveryRequest};

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::representation::require_public_capture_evidence;
use super::{
    execute_ctx_http_get, parse_http_url, resolve_target_url, sanitize_diagnostic_origin,
    verify_acquired_digest, AcquiredPage, ContentOutcome, FetchError, PendingPdfCacheCommit,
};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose};
use crate::calendar::now_unix_secs;
use crate::classify::{classify_response_with_headers, ResponseClassification};
use crate::extract::{self, ParsedHtml};
use crate::http_evidence::{HttpCacheEvidence, PublicCaptureRefusal};
use crate::policy::page_cache::{
    AcceptClass, CacheCommit, CacheWriteDisposition, CachedPageEntry, MirrorMetadata,
    PageCacheLookup,
};
use crate::policy::{
    is_markdown_content_type, parse_markdown_link_header, parse_retry_after_secs, plan_strategy,
    BlockReason, EscalationBackend, PageCacheKey, PrimaryTransport, RenderMode, SiteCache,
    SourceMode, StrategyPlan,
};
use crate::runtime::Acquisition;
#[cfg(test)]
use crate::runtime::RuntimeContext;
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

fn blocked_redirect(message: impl Into<String>) -> FetchError {
    FetchError::Transport(anyhow::Error::new(crate::transport::TransportError::new(
        TransportErrorKind::RedirectBlocked,
        message.into(),
    )))
}

fn ensure_search_site(raw: &str, sites: &[String]) -> Result<(), FetchError> {
    if !crate::policy::in_any_read_scope(raw, sites) {
        return Err(blocked_redirect(
            "destination outside requested search site",
        ));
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
    ctx: &dyn Acquisition,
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
            super::CtxHttpGetRequest {
                timeout,
                max_body_bytes: max_bytes,
                opts: options,
                purpose: RequestPurpose::TopLevelNavigation,
                authorized_origin,
                explicit_initiating_site: None,
            },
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
            check_probe(response).await?;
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

pub(in crate::fetch) async fn enforce_robots(
    ctx: &dyn Acquisition,
    client: &TransportClient,
    url: &str,
    fallback_host: &str,
    public_only: bool,
    fresh_since: Option<Instant>,
) -> Result<(), FetchError> {
    if !ctx
        .robots()
        .is_allowed_since(client, url, public_only, fresh_since)
        .await
    {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| fallback_host.to_string());
        return Err(FetchError::RobotsDisallowed {
            host,
            url: url.to_string(),
        });
    }
    Ok(())
}

pub(super) async fn check_robots_url(
    ctx: &dyn Acquisition,
    url: &str,
    fallback_host: &str,
    public_only: bool,
) -> Result<(), FetchError> {
    let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
    enforce_robots(ctx, &robots_client, url, fallback_host, public_only, None).await
}

pub(super) async fn check_capture_robots(
    ctx: &dyn Acquisition,
    client: &crate::transport::TransportClient,
    url: &url::Url,
    public_only: bool,
) -> Result<(), FetchError> {
    validate_capture_url(url, public_only)?;
    enforce_robots(
        ctx,
        client,
        url.as_str(),
        url.host_str().unwrap_or_default(),
        public_only,
        None,
    )
    .await
}

pub(super) fn classification_error_with_labels(
    final_url: String,
    classification: ResponseClassification,
    diagnostics: &crate::transport::DiagnosticHeaders,
    blocked_base: &str,
    rate_limited_base: &str,
    zero_status: bool,
) -> Option<FetchError> {
    let status_for = |status| if zero_status { 0 } else { status };
    match classification {
        ResponseClassification::Challenge {
            status,
            block_reason,
            reason,
        } => Some(FetchError::Challenge {
            url: final_url,
            status: status_for(status),
            block_reason,
            reason,
        }),
        ResponseClassification::RateLimited {
            status,
            retry_after_secs,
        } => {
            let base = match retry_after_secs {
                Some(secs) => format!("{rate_limited_base} (Retry-After: {secs}s)"),
                None => rate_limited_base.to_string(),
            };
            Some(FetchError::Blocked {
                url: final_url,
                status: status_for(status),
                reason: BlockReason::RateLimited,
                detail: format_block_detail(&base, diagnostics),
            })
        }
        ResponseClassification::Blocked { status, reason } => Some(FetchError::Blocked {
            url: final_url,
            status: status_for(status),
            reason,
            detail: format_block_detail(blocked_base, diagnostics),
        }),
        ResponseClassification::HttpError { status } => Some(FetchError::HttpError {
            url: final_url,
            status,
        }),
        ResponseClassification::Ok | ResponseClassification::JavaScriptShell { .. } => None,
    }
}

pub(super) fn classification_error(
    final_url: String,
    classification: ResponseClassification,
    diagnostics: &crate::transport::DiagnosticHeaders,
) -> Option<FetchError> {
    classification_error_with_labels(
        final_url,
        classification,
        diagnostics,
        "site blocked the request",
        "rate limited by origin",
        false,
    )
}

pub(super) fn definitive_header_challenge(
    response: &crate::transport::HttpResponse,
) -> Result<(), FetchError> {
    if let Some(challenge) = crate::classify::classify_definitive_challenge_headers(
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
    Ok(())
}

pub(super) fn probe_classification(
    response: &crate::transport::HttpResponse,
    requested_url: Option<&str>,
) -> Result<Option<ResponseClassification>, FetchError> {
    definitive_header_challenge(response)?;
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

async fn check_probe(response: HttpResponse) -> Result<HttpResponse, FetchError> {
    definitive_header_challenge(&response)?;
    let (response, ()) = super::inspect_response(response, reject_probe_challenge).await?;
    Ok(response)
}

fn reject_probe_challenge(response: &crate::transport::HttpResponse) -> Result<(), FetchError> {
    probe_classification(response, None).map(|_| ())
}

pub(super) fn reject_download_probe_challenge(
    response: &crate::transport::HttpResponse,
) -> Result<(), FetchError> {
    definitive_header_challenge(response)?;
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
    if let Some((block_reason, reason)) = crate::classify::detect_download_2xx_challenge(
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
    matches!(
        kind,
        Some(TransportErrorKind::ChallengeBlocked | TransportErrorKind::TlsCertificate)
    ) || error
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
    ctx: &dyn Acquisition,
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
        check_robots_url(ctx, effective.as_str(), &host, public_only).await?;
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
    /// Disables escalation-only `structured_api` (e.g. when `--find` or `--format html` is set).
    pub(super) disable_structured_api: bool,
    /// Keeps a file that pleb cannot read, instead of dropping its bytes with the error.
    pub(super) save_unsupported: bool,
}

pub(super) async fn acquire_page(
    ctx: &dyn Acquisition,
    req: AcquireRequest<'_>,
    mut trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    if req.public_only {
        ensure_public_only_url(req.parsed)?;
    }
    let host = req
        .parsed
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?;
    let lookup_ctx = CacheLookupContext::derive(ctx, &req).await?;
    let leader_guard = if let (Some(anon), Some(key)) = (
        ctx.anonymous(),
        in_flight_coalesce_key(ctx, &req, &lookup_ctx).await?,
    ) {
        match anon.enter_in_flight(key) {
            crate::runtime::InFlightRole::Leader(guard) => Some(guard),
            crate::runtime::InFlightRole::Follower(mut rx) => {
                let outcome = rx
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|guard| guard.clone());
                if let Some(crate::runtime::InFlightOutcome::Shared(shared)) = outcome {
                    if let Some(t) = trace.as_deref_mut() {
                        t.set_strategy(&shared.strategy);
                        t.escalated = shared.escalated;
                    }
                    return shared_in_flight_to_acquired_page(
                        ctx,
                        &req,
                        &lookup_ctx,
                        host,
                        &shared,
                    )
                    .await;
                }
                None
            }
        }
    } else {
        None
    };
    let mut page = Box::pin(acquire_page_inner(ctx, &req, &lookup_ctx, host, trace)).await?;
    maybe_store_daemon_digest(ctx, &req, &lookup_ctx, &mut page).await;
    if let Some(guard) = leader_guard {
        let outcome = match build_shared_in_flight_page(ctx, &req, &page).await {
            Some(shared) => crate::runtime::InFlightOutcome::Shared(shared),
            None => crate::runtime::InFlightOutcome::NotShareable,
        };
        guard.publish(outcome);
    }
    Ok(page)
}

type PageCacheProbe = (PageCacheLookup, u64, Option<u64>);

struct AttemptContext<'a> {
    ctx: &'a dyn Acquisition,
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

enum CacheLookupOutcome {
    FreshHit(Box<AcquiredPage>),
    Continue(Box<CacheRevalidationState>),
}

struct HttpRetryBudget {
    deadline: Instant,
    hop: usize,
    retried_406: bool,
    retried_429: bool,
    retried_network: bool,
}

struct ConditionalCacheState {
    effective_accept_markdown: bool,
    retried_unconditional: bool,
    skip_cache_admit: bool,
}

struct HttpEscalationState<'a> {
    fallback_used: bool,
    used_http1_fallback: bool,
    network_strategy: &'a str,
}

struct HttpLoopState<'a> {
    current_url: String,
    visited_refresh: std::collections::HashSet<String>,
    retry: HttpRetryBudget,
    cache: ConditionalCacheState,
    evidence: HttpCacheEvidence,
    escalation: HttpEscalationState<'a>,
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
    parsed_html: Option<ParsedHtml>,
    classification: ResponseClassification,
    cache: ConditionalCacheState,
    retried_406: bool,
    revalidated_digest: Option<String>,
    escalation: HttpEscalationState<'a>,
}

enum HttpHopOutcome {
    Response(Box<HttpResponse>),
    Escalated(Box<AcquiredPage>),
}

enum HttpAcquisitionOutcome<'a> {
    EarlyReturn(Box<AcquiredPage>),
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
    preserve_browser: bool,
}

struct NetworkPageCandidate<'a> {
    body: Vec<u8>,
    body_sha256: Option<String>,
    final_url: String,
    extract_base_url: Option<url::Url>,
    content_type: Option<String>,
    strategy: &'a str,
    parsed: Option<ParsedHtml>,
    mirror_metadata: Option<MirrorMetadata>,
    navigational_links: super::NavigationLinks,
    navigation_clipped: bool,
    admit_evidence: &'a HttpCacheEvidence,
}

fn cached_entry_is_html(entry: &CachedPageEntry) -> bool {
    !entry.is_mirror_representation()
        && !matches!(entry.strategy.as_str(), "markdown_negotiated" | "pdf")
        && (matches!(
            extract::extract_mime(entry.content_type.as_deref()).as_deref(),
            Some("text/html" | "application/xhtml+xml")
        ) || extract::has_positive_html_prefix(&entry.body, entry.content_type.as_deref()))
}

fn page_cache_entry_compatible(entry: &CachedPageEntry, req: &AcquireRequest<'_>) -> bool {
    entry.replay_allowed(req.public_only, req.respect_robots)
        && (req.source_mode == SourceMode::Literal
            || entry.markdown_discovery_checked
            || entry.strategy == "markdown_mirror"
            || entry.strategy == "markdown_negotiated"
            || entry.strategy == "pdf")
        && (!entry.is_mirror_representation() || req.source_mode != SourceMode::Literal)
        && (!req.collect_links
            || (!entry.is_mirror_representation() && entry.mirror_metadata.is_none())
            || entry.navigational_links.is_some())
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
    let rule = ctx.anonymous().and_then(|a| a.rules.get(host));
    // A learned browser preference must not preempt a fresh representation
    // for the effective Accept class. Explicit render rules still take priority.
    let fresh = matches!(
        lookup,
        Some((PageCacheLookup::Fresh(entry), _, _)) if page_cache_entry_compatible(entry, req)
    );
    // What the host's pages need says nothing about its PDFs, which no browser can read.
    let names_pdf = extract::url_path_ends_with_pdf(req.parsed.path());
    let learned = ((!fresh || req.no_cache) && !names_pdf)
        .then(|| ctx.anonymous().and_then(|a| a.site_cache.get(site_key)))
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
    let cef_proxy = ctx.proxy().cef_proxy_arg();
    let cef_available = !evidence_capture
        && !req.public_only
        && ctx.anonymous().is_some_and(|a| a.cef.is_available())
        && cef_proxy.is_ok();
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
        if ctx.proxy().is_active() {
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
            ctx.anonymous().is_some_and(|a| a.config.prefer_cdp),
        )
    };

    Ok(ResolvedPlan {
        plan,
        cef_available,
        cdp_renderer,
        preserve_browser,
    })
}

enum PrimaryBrowserOutcome {
    Finished(Box<std::result::Result<AcquiredPage, FetchError>>),
    /// Go on over the network, from the address of the PDF if the browser opened one.
    UseNetwork {
        opened_pdf: Option<String>,
    },
}

/// A PDF is read over the network, whatever render was asked for.
fn read_opened_pdf_over_network(err: &FetchError) -> Option<PrimaryBrowserOutcome> {
    let url = opened_pdf_url(err)?;
    crate::log::debug!("{err}; reading the PDF over the network");
    Some(PrimaryBrowserOutcome::UseNetwork {
        opened_pdf: Some(url.to_owned()),
    })
}

async fn try_primary_browser_acquisition(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    trace: Option<&mut super::FetchAttemptTrace>,
) -> PrimaryBrowserOutcome {
    use PrimaryBrowserOutcome::UseNetwork;
    let finished = |result| PrimaryBrowserOutcome::Finished(Box::new(result));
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
                return finished(Err(FetchError::CdpUnavailable(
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
                Ok(page) => finished(Ok(page)),
                Err(err) => {
                    if req.render_mode == RenderMode::Auto
                        && matches!(err, FetchError::Timeout { .. })
                    {
                        ctx.forget_site(site_key);
                    }
                    if let Some(outcome) = read_opened_pdf_over_network(&err) {
                        return outcome;
                    }
                    if is_non_fallback_render_error(&err) || !resolved.plan.allow_cronet_fallback {
                        return finished(Err(err));
                    }
                    crate::log::warn!(
                        "CDP render failed for {}: {}; falling back to network transport",
                        host,
                        err
                    );
                    UseNetwork { opened_pdf: None }
                }
            }
        }
        PrimaryTransport::Cef => {
            let Some(ctx) = ctx.anonymous() else {
                return finished(Err(FetchError::CefUnavailable(
                    "CEF needs an anonymous runtime".into(),
                )));
            };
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
                Ok((cef_res, parsed_html)) => {
                    let result =
                        classify_cef_result(ctx, url_str, cef_res, parsed_html, false).await;
                    result
                        .as_ref()
                        .err()
                        .and_then(read_opened_pdf_over_network)
                        .unwrap_or_else(|| finished(result))
                }
                Err(err) => {
                    if matches!(err, FetchError::Timeout { .. }) {
                        ctx.site_cache.forget(site_key);
                    }
                    if is_non_fallback_render_error(&err)
                        || matches!(err, FetchError::CefUnavailable(_))
                        || !resolved.plan.allow_cronet_fallback
                    {
                        return finished(Err(err));
                    }
                    crate::log::warn!(
                        "CEF render failed for {}: {}; falling back to network transport",
                        host,
                        err
                    );
                    UseNetwork { opened_pdf: None }
                }
            }
        }
        PrimaryTransport::Cronet => UseNetwork { opened_pdf: None },
    }
}

async fn evaluate_page_cache_lookup(
    attempt: &AttemptContext<'_>,
    lookup: Option<PageCacheProbe>,
    started_at: Instant,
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
    if let Some((mut lookup, gen, revision)) = lookup {
        state.observe(gen, revision);
        if let PageCacheLookup::Fresh(entry) | PageCacheLookup::Stale(entry) = &mut lookup {
            address_entry_as(entry, req.parsed);
        }
        match lookup {
            PageCacheLookup::Fresh(entry) if page_cache_entry_compatible(&entry, req) => {
                check_cached_robots(
                    ctx,
                    &entry,
                    host,
                    req.respect_robots,
                    req.public_only,
                    Some(started_at),
                )
                .await?;
                ensure_entry_within_limit(
                    lookup_ctx,
                    entry.content_type.as_deref(),
                    &entry.final_url,
                    entry.body.len(),
                )?;
                let digest = entry.body_sha256.clone();
                return Ok(CacheLookupOutcome::FreshHit(Box::new(
                    cached_entry_to_acquired_page(entry, Some(digest), false),
                )));
            }
            PageCacheLookup::Stale(entry)
                if page_cache_entry_compatible(&entry, req)
                    && entry.supports_conditional_revalidation() =>
            {
                check_cached_robots(
                    ctx,
                    &entry,
                    host,
                    req.respect_robots,
                    req.public_only,
                    Some(started_at),
                )
                .await?;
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
    req_opts: RequestHeaderOptions,
    state: &mut HttpLoopState<'a>,
    trace: &mut Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<HttpHopOutcome, FetchError> {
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
    let primary_res = if state.escalation.used_http1_fallback {
        let h1_client = ctx.http1_fallback_client().map_err(FetchError::Transport)?;
        execute_acquisition_get(ctx, &h1_client, &state.current_url, get).await
    } else {
        execute_acquisition_get(ctx, client, &state.current_url, get).await
    };
    match primary_res {
        Ok(resp) => Ok(HttpHopOutcome::Response(Box::new(resp))),
        Err(primary_err) => {
            if is_terminal_acquisition_error(&primary_err, evidence_capture) {
                return Err(map_acquisition_error(
                    &state.current_url,
                    primary_err,
                    lookup_ctx.max_bytes,
                ));
            }
            let remaining = state
                .retry
                .deadline
                .saturating_duration_since(Instant::now());
            if !(!state.retry.retried_network
                && is_retryable_network_error(&primary_err)
                && remaining >= Duration::from_millis(250))
            {
                return Err(map_acquisition_error(
                    &state.current_url,
                    primary_err,
                    lookup_ctx.max_bytes,
                ));
            }
            state.retry.retried_network = true;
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
                        check_probe(h1_resp).await?;
                        return Err(map_acquisition_error(
                            &state.current_url,
                            primary_err,
                            lookup_ctx.max_bytes,
                        ));
                    }
                    state.escalation.fallback_used = true;
                    state.escalation.used_http1_fallback = true;
                    state.escalation.network_strategy = h1_strategy;
                    if let Some(t) = trace.as_deref_mut() {
                        t.set_strategy(h1_strategy);
                        t.escalated = true;
                    }
                    Ok(HttpHopOutcome::Response(Box::new(h1_resp)))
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
                    if let Some(attempt) = try_browser_escalation(
                        ctx,
                        BrowserEscalationRequest {
                            backend: resolved.plan.escalation,
                            cdp_renderer: resolved.cdp_renderer.as_deref(),
                            site_key,
                            url: &state.current_url,
                            wait_for_selector: lookup_ctx.effective_selector,
                            required_for: None,
                        },
                        trace.as_deref_mut(),
                    )
                    .await
                    {
                        match attempt.outcome {
                            RendererEscalation::Completed(res) => {
                                return res.map(|page| HttpHopOutcome::Escalated(Box::new(page)));
                            }
                            RendererEscalation::Unavailable(err) => {
                                crate::log::warn!(
                                    "network error and {} escalation failed: {}",
                                    attempt.backend,
                                    err
                                );
                            }
                            RendererEscalation::RenderFailed(err) => {
                                if is_non_fallback_render_error(&err)
                                    || opened_pdf_elsewhere(&err, &state.current_url)
                                {
                                    return Err(err);
                                }
                                crate::log::warn!(
                                    "network error and {} escalation failed: {}",
                                    attempt.backend,
                                    err
                                );
                            }
                        }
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
        .and_then(|base| crate::transport::redirect_target(base, location).ok())
        .or_else(|| url::Url::parse(location).ok());
    let Some(target) = target else {
        return Err(blocked_redirect(format!(
            "blocked unsafe redirect to {location}"
        )));
    };
    if let Some(site) = site {
        ensure_search_site(target.as_str(), site)?;
    }
    if previous_network_evidence.redirect_urls.len() >= 10
        || !crate::policy::is_safe_redirect_url(req.parsed, &target)
        || (req.public_only && ensure_public_only_url(&target).is_err())
    {
        return Err(blocked_redirect(format!(
            "blocked unsafe redirect to {target}"
        )));
    }
    if !req.mode.is_public_capture() && req.respect_robots {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        robots_client
            .check_destination(&target, req.parsed.host_str().unwrap_or_default())
            .await
            .map_err(FetchError::Transport)?;
        enforce_robots(
            ctx,
            &robots_client,
            target.as_str(),
            host,
            req.public_only,
            None,
        )
        .await?;
    }
    Ok(target.into())
}

async fn build_verified_pdf_page(
    attempt: &AttemptContext<'_>,
    cache_state: &CacheRevalidationState,
    state: &HttpLoopState<'_>,
    mut resp: HttpResponse,
    cache_evidence: HttpCacheEvidence,
) -> std::result::Result<AcquiredPage, FetchError> {
    let AttemptContext {
        ctx,
        req,
        lookup_ctx,
        ..
    } = *attempt;
    let evidence_capture = req.mode.is_public_capture();
    let static_probe = matches!(req.mode, AcquisitionMode::StaticReveal);
    let expected_sha256 = req.expected_sha256.filter(|_| !static_probe);
    let final_url = resp.final_url;
    let can_store = !evidence_capture
        && !state.retry.retried_406
        && can_admit_final_urls(ctx, &final_url, None)
        && ctx.anonymous().is_some_and(|a| {
            a.page_cache.can_admit_store(
                resp.status,
                ContentOutcome::Complete,
                resp.body.len(),
                &cache_evidence,
                now_unix_secs(),
            )
        });
    if !can_store {
        cache_state
            .evict_stale(ctx, lookup_ctx.cache_key.as_deref())
            .await;
    }
    let acquired_sha256 =
        verify_acquired_digest(super::body_digest(&mut resp.body).await?, expected_sha256)?;
    let pending_pdf_cache = (can_store && !state.cache.skip_cache_admit)
        .then(|| {
            lookup_ctx
                .cache_key
                .as_deref()
                .and_then(|key| cache_state.observation(key))
        })
        .flatten()
        .map(|observation| PendingPdfCacheCommit {
            observation,
            request_url: req.parsed.to_string(),
            evidence: cache_evidence.clone(),
        });
    Ok(AcquiredPage {
        acquired_sha256: Some(acquired_sha256),
        escalated: state.escalation.fallback_used,
        pending_pdf_cache,
        ..AcquiredPage::new(
            resp.body,
            final_url,
            resp.status,
            Some("application/pdf".to_string()),
            state.escalation.network_strategy.to_string(),
            Some(cache_evidence),
        )
    })
}

struct ClassifiedBody {
    raw_body: Vec<u8>,
    parsed_html: Option<ParsedHtml>,
    classification: ResponseClassification,
    refresh: Option<url::Url>,
}

fn classify_download(
    response: HttpResponse,
    requested: url::Url,
    content_type: Option<&str>,
    is_html: bool,
    follow_refresh: bool,
) -> Result<ClassifiedBody, FetchError> {
    // Structured inputs need only a small classification prefix. Their own
    // parser applies its byte limit before decoding the rest.
    let structured = !is_html
        && extract::data::detect_data_format(extract::extract_mime(content_type).as_deref())
            .is_some();
    let raw_body = response.body;
    let scan = if structured {
        &raw_body[..raw_body.len().min(64 * 1024)]
    } else {
        &raw_body
    };
    let body = extract::decode_text_bytes_cow(scan, content_type);
    let mut parsed_html = None;
    let classification = classify_response_with_headers(
        response.status,
        is_html,
        Some(requested.as_str()),
        Some(&response.final_url),
        &body,
        &response.diagnostics,
        &mut parsed_html,
    );
    let refresh = if response.status == 200
        && is_html
        && follow_refresh
        && extract::dom::may_contain_meta_refresh(&body)
    {
        if let ResponseClassification::Challenge {
            status,
            block_reason,
            reason,
        } = classification
        {
            return Err(FetchError::Challenge {
                url: response.final_url,
                status,
                block_reason,
                reason,
            });
        }
        super::projection_checkpoint()?;
        let base = url::Url::parse(&response.final_url).unwrap_or(requested);
        parsed_html
            .get_or_insert_with(|| ParsedHtml::parse(&body))
            .inspect_meta_refresh(&base)
            .transpose()
            .map_err(|()| {
                FetchError::InvalidUrl(
                    "meta-refresh redirect URL must not contain userinfo credentials".into(),
                )
            })?
    } else {
        None
    };
    Ok(ClassifiedBody {
        raw_body,
        parsed_html,
        classification,
        refresh,
    })
}

async fn check_meta_refresh_target(
    attempt: &AttemptContext<'_>,
    next_url: url::Url,
    visited_refresh: &mut std::collections::HashSet<String>,
) -> Result<Option<String>, FetchError> {
    let AttemptContext { ctx, req, host, .. } = *attempt;
    if req.public_only && ensure_public_only_url(&next_url).is_err() {
        return Err(blocked_redirect("blocked non-public meta-refresh redirect"));
    }
    let blocked_auth_pivot = if let Some(auth_origin) = req.authorized_origin {
        if auth_origin.scheme() == "https" && next_url.scheme() != "https" {
            return Err(blocked_redirect(
                "blocked https-to-http meta-refresh downgrade",
            ));
        }
        CanonicalOrigin::from_url(&next_url).ok().as_ref() != Some(auth_origin)
    } else {
        false
    };
    if blocked_auth_pivot {
        return Ok(None);
    }
    let next_str = next_url.to_string();
    if !visited_refresh.insert(next_str.clone()) {
        return Ok(None);
    }
    if !req.mode.is_public_capture() && req.respect_robots {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        robots_client
            .check_destination(&next_url, req.parsed.host_str().unwrap_or_default())
            .await
            .map_err(FetchError::Transport)?;
        enforce_robots(ctx, &robots_client, &next_str, host, req.public_only, None).await?;
    }
    Ok(Some(next_str))
}

async fn run_http_acquisition_loop<'a>(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    cache_state: &mut CacheRevalidationState,
    client: &'a TransportClient,
    fallback_used: bool,
    opened_pdf: Option<String>,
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
    let browser_redirect = opened_pdf.is_some();
    let redirect_urls = match (&opened_pdf, &cache_state.stale_entry) {
        (Some(pdf_url), _) => vec![pdf_url.clone()],
        (None, Some(entry)) => entry.redirect_urls.clone(),
        (None, None) => Vec::new(),
    };
    let current_url = opened_pdf
        .or_else(|| {
            cache_state
                .stale_entry
                .as_ref()
                .map(|e| e.final_url.clone())
        })
        .unwrap_or_else(|| url_str.to_string());
    let mut state = HttpLoopState {
        visited_refresh: std::collections::HashSet::from([current_url.clone()]),
        current_url,
        retry: HttpRetryBudget {
            deadline: Instant::now() + ctx.timeout(),
            hop: 0,
            retried_406: false,
            retried_429: false,
            retried_network: false,
        },
        cache: ConditionalCacheState {
            effective_accept_markdown: lookup_ctx.accept_markdown(),
            retried_unconditional: false,
            // Only a browser follows this redirect, so the PDF is not what the URL serves.
            skip_cache_admit: browser_redirect,
        },
        evidence: HttpCacheEvidence {
            verified_public_egress: req.public_only,
            redirect_urls,
            cache_evidence_complete: true,
            ..Default::default()
        },
        escalation: HttpEscalationState {
            fallback_used,
            used_http1_fallback: false,
            network_strategy,
        },
    };

    loop {
        // Check the next hop before issuing any request. Includes HTML
        // refreshes as well as HTTP redirects and the initial destination.
        if let Some(site) = site {
            ensure_search_site(&state.current_url, site)?;
        }
        let remaining_now = state
            .retry
            .deadline
            .saturating_duration_since(Instant::now());
        if remaining_now.is_zero() {
            return Err(FetchError::Timeout {
                url: state.current_url,
                detail: format!("request timed out after {:?}", ctx.timeout()),
            });
        }
        if let Ok(cur_parsed) = url::Url::parse(&state.current_url) {
            if req.public_only {
                ensure_public_only_url(&cur_parsed)?;
            }
            if !cur_parsed.username().is_empty() || cur_parsed.password().is_some() {
                state
                    .evidence
                    .record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
            }
            if !evidence_capture
                && ctx
                    .resolve_web_bot_auth_signer_for_url(&cur_parsed)
                    .await
                    .map_err(FetchError::Transport)?
                    .is_some()
            {
                state
                    .evidence
                    .record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
            }
        }
        let send_validators = state.retry.hop == 0
            && !state.cache.retried_unconditional
            && cache_state
                .stale_entry
                .as_ref()
                .is_some_and(|e| e.final_url == state.current_url);
        let req_opts = RequestHeaderOptions {
            accept_markdown: state.cache.effective_accept_markdown,
            stateless_anonymous: lookup_ctx.cache_eligible,
            public_only: req.public_only,
            named_host: req.parsed.host_str().map(str::to_string),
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
        let mut resp = match execute_http_hop_with_fallback(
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
            HttpHopOutcome::Response(resp) => *resp,
            HttpHopOutcome::Escalated(escalated_page) => {
                return Ok(HttpAcquisitionOutcome::EarlyReturn(escalated_page));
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
        cache_evidence.merge_hop(&state.evidence);
        state.evidence = cache_evidence.clone();

        let has_new_304_freshness = !resp.cache_evidence.cache_control.is_empty()
            || resp.cache_evidence.expires.is_some()
            || resp.cache_evidence.date.is_some()
            || resp.cache_evidence.age_secs.is_some();
        let advertised_on_304 = (status == 304
            && send_validators
            && req.source_mode != SourceMode::Literal
            && final_url == state.current_url
            && cache_state
                .stale_entry
                .as_ref()
                .is_some_and(cached_entry_is_html))
        .then(|| {
            let base = url::Url::parse(&final_url).unwrap_or_else(|_| req.parsed.clone());
            link_header
                .as_deref()
                .and_then(|h| parse_markdown_link_header(h, &base))
        })
        .flatten();

        let revalidation = if send_validators {
            evaluate_revalidation_transition(
                ctx,
                cache_state,
                RevalidationCheck {
                    cache_key: lookup_ctx.cache_key.as_deref(),
                    status,
                    final_url: &final_url,
                    expected_req_url: &state.current_url,
                    evidence: &cache_evidence,
                    expected_sha256: expected_sha256.or(probe_pin),
                    invalidate_markdown_discovery: advertised_on_304.is_some(),
                },
            )
            .await?
        } else {
            RevalidationTransition::NotApplicable
        };
        let follow_redirect = matches!(revalidation, RevalidationTransition::FollowRedirect)
            || (site.is_some() && matches!(status, 301 | 302 | 303 | 307 | 308));
        if follow_redirect {
            if let Some(loc) = location_header.as_deref() {
                let next_url = resolve_conditional_or_site_redirect(
                    attempt,
                    site,
                    &state.current_url,
                    loc,
                    &state.evidence,
                )
                .await?;
                state.evidence.redirect_urls.push(next_url.clone());
                state.cache.retried_unconditional = true;
                state.current_url = next_url;
                continue;
            }
        }
        match revalidation {
            RevalidationTransition::Refreshed { entry, digest } => {
                let refreshed = *entry;
                ensure_entry_within_limit(
                    lookup_ctx,
                    refreshed.content_type.as_deref(),
                    &refreshed.final_url,
                    refreshed.body.len(),
                )?;
                if advertised_on_304.is_some() {
                    // Track the refreshed entry's new revision so a successful mirror
                    // commit replaces it via CAS rather than failing a stale revision check.
                    cache_state.observed_revision = Some(refreshed.revision);
                    cache_state.stale_evict_revision = Some(refreshed.revision);
                    let max_chain_expires_at_unix = if has_new_304_freshness {
                        cache_evidence.max_chain_expires_at_unix
                    } else {
                        Some(
                            cache_evidence
                                .max_chain_expires_at_unix
                                .map_or(refreshed.expires_at_unix, |d| {
                                    d.min(refreshed.expires_at_unix)
                                }),
                        )
                    };
                    let refreshed_evidence = HttpCacheEvidence {
                        verified_public_egress: refreshed.verified_public_egress,
                        markdown_discovery_checked: true,
                        redirect_urls: refreshed.redirect_urls,
                        etag: refreshed.etag,
                        last_modified: refreshed.last_modified,
                        cache_control: refreshed.cache_control,
                        vary: refreshed.vary,
                        expires: refreshed.expires,
                        date: refreshed.date,
                        age_secs: refreshed.age_secs,
                        max_chain_expires_at_unix,
                        received_at_unix: cache_evidence.received_at_unix,
                        anonymous_cache_request: cache_evidence.anonymous_cache_request,
                        cache_evidence_complete: true,
                        ..Default::default()
                    };
                    return Ok(HttpAcquisitionOutcome::Classified(Box::new(
                        HttpClassifiedResponse {
                            status: 200,
                            final_url: refreshed.final_url,
                            content_type: refreshed.content_type,
                            link_header,
                            diagnostics,
                            cache_evidence: refreshed_evidence,
                            is_html: true,
                            raw_body: refreshed.body,
                            parsed_html: None,
                            classification: ResponseClassification::Ok,
                            cache: state.cache,
                            retried_406: state.retry.retried_406,
                            revalidated_digest: Some(digest),
                            escalation: state.escalation,
                        },
                    )));
                }
                return Ok(HttpAcquisitionOutcome::EarlyReturn(Box::new(
                    cached_entry_to_acquired_page(refreshed, Some(digest), true),
                )));
            }
            RevalidationTransition::RetryUnconditional { skip_cache_admit } => {
                // 304 lost a revision/eviction race or changed URI: retry unconditionally
                // and skip cache admission so the retry cannot overwrite a newer record or
                // resurrect an evicted entry.
                state.cache.skip_cache_admit |= skip_cache_admit;
                state.cache.retried_unconditional = true;
                state.current_url = url_str.to_string();
                continue;
            }
            RevalidationTransition::NotApplicable | RevalidationTransition::FollowRedirect => {}
        }

        if !evidence_capture && req.respect_robots && final_url != url_str {
            if let Err(robots_err) = check_robots_url(ctx, &final_url, host, req.public_only).await
            {
                // Keep challenge-over-robots precedence.
                check_probe(resp).await?;
                return Err(robots_err);
            }
        }

        let declared_html = matches!(
            extract::extract_mime(content_type.as_deref()).as_deref(),
            Some("text/html" | "application/xhtml+xml")
        );
        let sniffed_html = extract::has_positive_html_prefix(&resp.body, content_type.as_deref());
        let is_html = resp.is_html() || sniffed_html;
        cache_evidence.markdown_discovery_checked |= !is_html;

        if status == 406 && state.cache.effective_accept_markdown && !state.retry.retried_406 {
            check_probe(resp).await?;
            state.cache.effective_accept_markdown = false;
            state.retry.retried_406 = true;
            state.cache.retried_unconditional = true;
            continue;
        }
        if status == 429 && !state.retry.retried_429 {
            resp = check_probe(resp).await?;
            if let Some(secs) = parse_retry_after_secs(diagnostics.retry_after.as_deref()) {
                if secs <= 5 {
                    let wait = if secs == 0 {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_secs(secs)
                    };
                    if state
                        .retry
                        .deadline
                        .saturating_duration_since(Instant::now())
                        > wait
                    {
                        tokio::time::sleep(wait).await;
                        state.retry.retried_429 = true;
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
                let page =
                    build_verified_pdf_page(attempt, cache_state, &state, resp, cache_evidence)
                        .await?;
                return Ok(HttpAcquisitionOutcome::EarlyReturn(Box::new(page)));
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
                let content_type = detected_mime.or(content_type);
                let byte_count = resp.body.len();
                let saved_file = if req.save_unsupported && !evidence_capture {
                    super::save_unsupported_file(
                        ctx,
                        [req.parsed.as_str(), &final_url],
                        content_type.as_deref(),
                        resp.body,
                        &cache_evidence,
                    )
                    .await
                } else {
                    None
                };
                return Err(FetchError::UnsupportedContentType {
                    url: final_url,
                    content_type,
                    byte_count,
                    reason: super::UnsupportedContentReason::BinaryPayload,
                    saved_file,
                });
            }
        }

        let follow_refresh = state.retry.hop < MAX_META_REFRESH_HOPS;
        let requested = req.parsed.clone();
        let mime = content_type.clone();
        let ClassifiedBody {
            raw_body,
            parsed_html,
            classification,
            refresh,
        } = super::run_projection(move || {
            classify_download(resp, requested, mime.as_deref(), is_html, follow_refresh)
        })
        .await?;
        if let Some(next) = refresh {
            if let Some(next_str) =
                check_meta_refresh_target(attempt, next, &mut state.visited_refresh).await?
            {
                state.evidence.redirect_urls.push(next_str.clone());
                state.current_url = next_str;
                state.retry.hop += 1;
                continue;
            }
        }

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
                parsed_html,
                classification,
                cache: state.cache,
                retried_406: state.retry.retried_406,
                revalidated_digest: None,
                escalation: state.escalation,
            },
        )));
    }
}

async fn finalize_network_page(
    commit: &PageCommitContext<'_>,
    mut page: NetworkPageCandidate<'_>,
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
        && ctx.anonymous().is_some_and(|a| {
            a.page_cache.can_admit_store(
                commit.status,
                ContentOutcome::Complete,
                page.body.len(),
                page.admit_evidence,
                now,
            )
        });
    if !can_store {
        commit
            .cache_state
            .evict_stale(ctx, lookup_ctx.cache_key.as_deref())
            .await;
    }
    let digest = match page.body_sha256 {
        Some(digest) => digest,
        None => super::body_digest(&mut page.body).await?,
    };
    let acquired_sha256 = verify_acquired_digest(digest, expected_sha256)?;
    // Self-negotiation uses only the independent Markdown key below.
    // Never alias that response to the initial HTML Accept class.
    let negotiated_after_html =
        page.strategy == "markdown_negotiated" && page.mirror_metadata.is_some();
    if can_store
        && !commit.skip_cache_admit
        && !negotiated_after_html
        && probe_pin.is_none_or(|pin| acquired_sha256.eq_ignore_ascii_case(pin))
    {
        if let Some(observation) = lookup_ctx
            .cache_key
            .as_deref()
            .and_then(|key| commit.cache_state.observation(key))
        {
            ctx.commit_page(CacheCommit {
                observation,
                disposition: CacheWriteDisposition::Commit {
                    input: &crate::policy::PageCacheStoreInput {
                        request_url: req.parsed.to_string(),
                        final_url: page.final_url.clone(),
                        extract_base_url: page.extract_base_url.as_ref().map(|u| u.to_string()),
                        navigational_links: (page.strategy == "markdown_mirror"
                            && !page.navigation_clipped)
                            .then(|| cache_navigation(&page.navigational_links)),
                        status_code: commit.status,
                        content_type: page.content_type.clone(),
                        strategy: page.strategy.to_string(),
                        content_outcome: ContentOutcome::Complete,
                        body: &page.body,
                    },
                    evidence: page.admit_evidence,
                    now_unix: now,
                    body_sha256: &acquired_sha256,
                    mirror_metadata: page.mirror_metadata.as_ref(),
                },
            })
            .await;
        }
    }
    if !evidence_capture && !static_probe && !commit.preserve_browser {
        ctx.forget_site(site_key);
    }
    Ok(AcquiredPage {
        acquired_sha256: Some(acquired_sha256),
        extract_base_url: page.extract_base_url,
        escalated: commit.fallback_used,
        parsed: page.parsed,
        mirror_metadata: page.mirror_metadata,
        navigational_links: page.navigational_links,
        navigation_clipped: page.navigation_clipped,
        ..AcquiredPage::new(
            page.body,
            page.final_url,
            commit.status,
            page.content_type,
            page.strategy.to_string(),
            Some(page.admit_evidence.clone()),
        )
    })
}

impl HttpClassifiedResponse<'_> {
    /// Transfer ownership into the worker and return the same parsed arena
    /// for subsequent projection. A cancelled request can discard both.
    async fn inspect_html<T: Send + 'static>(
        &mut self,
        inspect: impl FnOnce(&ParsedHtml) -> T + Send + 'static,
    ) -> Result<T, FetchError> {
        let raw = std::mem::take(&mut self.raw_body);
        let mime = self.content_type.clone();
        let parsed = self.parsed_html.take();
        let (raw, parsed, result) = super::run_projection(move || {
            let html = parsed.unwrap_or_else(|| {
                ParsedHtml::parse(&extract::decode_text_bytes_cow(&raw, mime.as_deref()))
            });
            super::projection_checkpoint()?;
            let result = inspect(&html);
            Ok((raw, html, result))
        })
        .await?;
        self.raw_body = raw;
        self.parsed_html = Some(parsed);
        Ok(result)
    }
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
    let (metadata, navigation) = response
        .inspect_html(move |html| {
            let meta = html.document_metadata();
            let metadata = MirrorMetadata {
                title: html.title().filter(|t| t.len() <= 4096),
                author: meta.author,
                published_date: meta.published_date,
                is_paid_content: meta.is_paid_content,
            };
            let navigation = html.navigation(&nav_base, crate::extract::dom::Navigation::mirror());
            (metadata, navigation)
        })
        .await?;
    let self_request = mirror.self_request;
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
            body_sha256: mirror.body_sha256,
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
            navigational_links: navigation.links,
            navigation_clipped: navigation.omitted,
            admit_evidence: &combined,
        },
    )
    .await?;
    page.cached = mirror.cached;
    if let (Some(observation), Some(digest)) = (mirror.lookup, page.acquired_sha256.as_deref()) {
        if !commit.skip_cache_admit && (self_request || mirror.url != *req.parsed) {
            if PageCacheKey::build(&mirror.url, AcceptClass::MarkdownNegotiate).key_hex()
                != observation.key
                || !page_cache_url_allowed(ctx, &mirror.url)
            {
                evict_cache_observation(ctx, observation).await;
                return Ok(Some(page));
            }
            ctx.commit_page(CacheCommit {
                observation,
                disposition: CacheWriteDisposition::Commit {
                    input: &crate::policy::PageCacheStoreInput {
                        request_url: mirror.url.to_string(),
                        final_url: mirror.url.to_string(),
                        extract_base_url: None,
                        navigational_links: (self_request
                            && cache_html
                            && !page.navigation_clipped)
                            .then(|| cache_navigation(&page.navigational_links)),
                        status_code: 200,
                        content_type: mirror.content_type,
                        strategy: "markdown_negotiated".into(),
                        content_outcome: ContentOutcome::Complete,
                        body: &page.body,
                    },
                    evidence: if self_request {
                        &combined
                    } else {
                        &mirror.cache_evidence
                    },
                    now_unix: now_unix_secs(),
                    body_sha256: digest,
                    mirror_metadata: if self_request && cache_html {
                        page.mirror_metadata.as_ref()
                    } else {
                        None
                    },
                },
            })
            .await;
        }
    }
    Ok(Some(page))
}

fn merge_prior_http_custody(page: &mut AcquiredPage, prior: &HttpCacheEvidence) {
    if page.strategy != "cef" {
        return;
    }
    let custody = page.cef_custody.get_or_insert_default();
    if prior.has_no_store_any_hop() {
        custody.has_no_store = true;
    }
    if prior.had_set_cookie_any_hop {
        custody.has_set_cookie = true;
    }
    if !prior.redirect_urls.is_empty() {
        let mut merged = Vec::with_capacity(
            prior
                .redirect_urls
                .len()
                .saturating_add(custody.redirect_urls.len()),
        );
        for url in prior
            .redirect_urls
            .iter()
            .chain(custody.redirect_urls.iter())
        {
            if merged.last() != Some(url) {
                merged.push(url.clone());
            }
        }
        if merged.len() > crate::transport::cef::MAX_CUSTODY_REDIRECT_URLS {
            custody.complete = false;
            merged.truncate(crate::transport::cef::MAX_CUSTODY_REDIRECT_URLS);
        }
        custody.redirect_urls = merged;
    }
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
    // Escalation-only SPA metadata APIs (`docs/89` §5.3): try strictly after `incomplete_shell`
    // classification and BEFORE launching CEF/CDP.
    if let Ok(final_parsed) = url::Url::parse(&response.final_url) {
        if let Some(candidate) = crate::policy::resolve_spa_api_escalation(&final_parsed) {
            if let Some(api_page) = source::try_fetch_spa_api_escalation(
                ctx,
                req,
                &final_parsed,
                &candidate,
                &response.cache_evidence,
            )
            .await?
            {
                if let Some(t) = trace {
                    t.escalated = true;
                    t.set_strategy("structured_api");
                }
                return Ok(api_page);
            }
        }
    }
    let mut escalation_failure: Option<(&'static str, String)> = None;
    if let Some(attempt) = try_browser_escalation(
        ctx,
        BrowserEscalationRequest {
            backend: resolved.plan.escalation,
            cdp_renderer: resolved.cdp_renderer.as_deref(),
            site_key,
            url: &response.final_url,
            wait_for_selector: lookup_ctx.effective_selector,
            required_for,
        },
        trace,
    )
    .await
    {
        match attempt.outcome {
            RendererEscalation::Completed(res) => {
                let mut page = (*res)?;
                merge_prior_http_custody(&mut page, &response.cache_evidence);
                return Ok(page);
            }
            RendererEscalation::Unavailable(err) => return Err(err),
            RendererEscalation::RenderFailed(err) => {
                if is_non_fallback_render_error(&err)
                    || opened_pdf_elsewhere(&err, &response.final_url)
                {
                    return Err(err);
                }
                crate::log::warn!(
                    "JS shell detected ({}) on {} and {} escalation failed: {}",
                    reason,
                    host,
                    attempt.backend,
                    err
                );
                escalation_failure = Some((attempt.backend, err.to_string()));
            }
        }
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
    Ok(AcquiredPage {
        content_outcome: ContentOutcome::IncompleteShell,
        escalated: response.escalation.fallback_used,
        warning,
        parsed: response.parsed_html,
        ..AcquiredPage::new(
            response.raw_body,
            response.final_url,
            response.status,
            response.content_type,
            response.escalation.network_strategy.to_string(),
            Some(response.cache_evidence),
        )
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
    if let Some(attempt) = try_browser_escalation(
        ctx,
        BrowserEscalationRequest {
            backend: resolved.plan.escalation,
            cdp_renderer: resolved.cdp_renderer.as_deref(),
            site_key,
            url: &response.final_url,
            wait_for_selector: lookup_ctx.effective_selector,
            required_for,
        },
        trace,
    )
    .await
    {
        match attempt.outcome {
            RendererEscalation::Completed(res) => {
                let mut page = (*res)?;
                merge_prior_http_custody(&mut page, &response.cache_evidence);
                return Ok(page);
            }
            RendererEscalation::Unavailable(err) => return Err(err),
            RendererEscalation::RenderFailed(err) => {
                if is_non_fallback_render_error(&err)
                    || opened_pdf_elsewhere(&err, &response.final_url)
                {
                    return Err(err);
                }
                return Err(render_failure(attempt.backend, err));
            }
        }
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

async fn advertised_markdown_url(
    response: &mut HttpClassifiedResponse<'_>,
    requested: &url::Url,
    allow_html_probe: bool,
) -> Result<Option<url::Url>, FetchError> {
    let base = url::Url::parse(&response.final_url).unwrap_or_else(|_| requested.clone());
    if let Some(url) = response
        .link_header
        .as_deref()
        .and_then(|h| parse_markdown_link_header(h, &base))
    {
        return Ok(Some(url));
    }
    response
        .inspect_html(move |doc| doc.markdown_advertisement(&base, allow_html_probe))
        .await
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
        advertised_markdown_url(&mut response, req.parsed, true)
            .await?
            .is_none()
            .then_some(lookup_ctx.html_key.as_str())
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
                skip_cache_admit: response.cache.skip_cache_admit,
                fallback_used: response.escalation.fallback_used,
                preserve_browser: resolved.preserve_browser,
            };
            if response.cache.effective_accept_markdown
                && !response.is_html
                && response.status < 400
                && is_markdown_content_type(response.content_type.as_deref())
            {
                return finalize_network_page(
                    &commit,
                    NetworkPageCandidate {
                        body: response.raw_body,
                        body_sha256: None,
                        final_url: response.final_url,
                        extract_base_url: None,
                        content_type: response.content_type,
                        strategy: "markdown_negotiated",
                        parsed: None,
                        mirror_metadata: None,
                        navigational_links: Vec::new(),
                        navigation_clipped: false,
                        admit_evidence: &html_cache_evidence,
                    },
                )
                .await;
            }

            let mut fallback = None;
            if req.source_mode != SourceMode::Literal && response.status == 200 && response.is_html
            {
                let already_negotiated = response.cache.effective_accept_markdown
                    || response.retried_406
                    || is_markdown_content_type(response.content_type.as_deref());
                let advertised = advertised_markdown_url(
                    &mut response,
                    req.parsed,
                    !already_negotiated && req.source_mode == SourceMode::Auto,
                )
                .await?;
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

            let mut page = finalize_network_page(
                &commit,
                NetworkPageCandidate {
                    body: response.raw_body,
                    body_sha256: None,
                    final_url: response.final_url,
                    extract_base_url: None,
                    content_type: response.content_type,
                    strategy: response.escalation.network_strategy,
                    parsed: response.parsed_html,
                    mirror_metadata: None,
                    navigational_links: Vec::new(),
                    navigation_clipped: false,
                    admit_evidence: fallback.as_ref().unwrap_or(&html_cache_evidence),
                },
            )
            .await?;
            if let Some(digest) = response.revalidated_digest {
                page.cached = true;
                page.acquisition_source = crate::history::AcquisitionSource::Revalidated;
                page.acquired_sha256.get_or_insert(digest);
            }
            Ok(page)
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
    ctx: &dyn Acquisition,
    req: &AcquireRequest<'_>,
    lookup_ctx: &CacheLookupContext<'_>,
    host: &str,
    mut trace: Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let started_at = Instant::now();
    let site_key = SiteCache::key(req.parsed);
    let attempt = AttemptContext {
        ctx,
        req,
        lookup_ctx,
        host,
        site_key: &site_key,
    };
    let lookup = match lookup_ctx.cache_key.as_ref() {
        Some(key) => ctx.lookup_page(key.clone(), now_unix_secs()).await,
        None => None,
    };
    let fresh_matches_pin = matches!(
        &lookup,
        Some((PageCacheLookup::Fresh(entry), _, _))
            if page_cache_entry_compatible(entry, req)
                && !matches!(req.render_mode, RenderMode::Cef | RenderMode::Cdp)
                && req
                    .expected_sha256
                    .is_none_or(|pin| entry.body_sha256.eq_ignore_ascii_case(pin))
    );
    let stale_in_page_cache = matches!(&lookup, Some((PageCacheLookup::Stale(_), _, _)));
    let resolved = resolve_acquisition_plan(&attempt, lookup.as_ref(), trace.as_deref_mut())?;

    if !fresh_matches_pin && !stale_in_page_cache {
        if let Some(page) =
            try_daemon_digest_lookup(ctx, req, lookup_ctx, host, Some(started_at)).await?
        {
            return Ok(page);
        }
    }

    let fallback_used = resolved.plan.primary != PrimaryTransport::Cronet;
    let opened_pdf =
        match try_primary_browser_acquisition(&attempt, &resolved, trace.as_deref_mut()).await {
            PrimaryBrowserOutcome::Finished(result) => return *result,
            PrimaryBrowserOutcome::UseNetwork { opened_pdf } => {
                opened_pdf.filter(|pdf_url| !same_document(pdf_url, req.parsed.as_str()))
            }
        };

    if let Some(pdf_url) = opened_pdf {
        if let Some(page) = Box::pin(read_pdf_elsewhere(
            &attempt, &resolved, &pdf_url, &mut trace,
        ))
        .await?
        {
            return Ok(page);
        }
    }

    let mut cache_state = match evaluate_page_cache_lookup(&attempt, lookup, started_at).await? {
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

    let result = match run_http_acquisition_loop(
        &attempt,
        &resolved,
        &mut cache_state,
        client,
        fallback_used,
        None,
        &mut trace,
    )
    .await
    {
        Ok(HttpAcquisitionOutcome::EarlyReturn(page)) => return Ok(*page),
        Ok(HttpAcquisitionOutcome::Classified(response)) => {
            dispatch_classified_response(
                &attempt,
                &resolved,
                &cache_state,
                client,
                *response,
                trace.as_deref_mut(),
            )
            .await
        }
        Err(err) => Err(err),
    };
    let err = match result {
        Ok(page) => return Ok(page),
        Err(err) => err,
    };
    if let Some(pdf_url) = opened_pdf_url(&err) {
        if let Some(page) =
            Box::pin(read_pdf_elsewhere(&attempt, &resolved, pdf_url, &mut trace)).await?
        {
            return Ok(page);
        }
    }
    Err(err)
}

/// Reads the PDF that a page opened by script, as if the page had redirected there. Returns
/// `None` if this request may not follow it. Callers box this rare path, which would otherwise
/// double the stack that every fetch needs.
async fn read_pdf_elsewhere(
    attempt: &AttemptContext<'_>,
    resolved: &ResolvedPlan,
    pdf_url: &str,
    trace: &mut Option<&mut super::FetchAttemptTrace>,
) -> std::result::Result<Option<AcquiredPage>, FetchError> {
    let target = url::Url::parse(pdf_url).map_err(|err| FetchError::InvalidUrl(err.to_string()))?;
    let mut visited = std::collections::HashSet::from([attempt.req.parsed.to_string()]);
    let Some(target) = check_meta_refresh_target(attempt, target, &mut visited).await? else {
        return Ok(None);
    };
    // The browser has shown what it can: a PDF.
    let network_only = ResolvedPlan {
        plan: StrategyPlan {
            escalation: EscalationBackend::None,
            ..resolved.plan
        },
        cdp_renderer: resolved.cdp_renderer.clone(),
        ..*resolved
    };
    let lazy_client;
    let client = match attempt.req.override_client {
        Some(client) => client,
        None => {
            lazy_client = attempt.ctx.client().map_err(FetchError::Transport)?;
            &lazy_client
        }
    };
    let mut cache_state = CacheRevalidationState::default();
    match run_http_acquisition_loop(
        attempt,
        &network_only,
        &mut cache_state,
        client,
        true,
        Some(target),
        trace,
    )
    .await?
    {
        HttpAcquisitionOutcome::EarlyReturn(page) => Ok(Some(*page)),
        HttpAcquisitionOutcome::Classified(response) => dispatch_classified_response(
            attempt,
            &network_only,
            &cache_state,
            client,
            *response,
            trace.as_deref_mut(),
        )
        .await
        .map(Some),
    }
}
