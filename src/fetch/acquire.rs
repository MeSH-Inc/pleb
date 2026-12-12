use std::sync::Arc;
use std::time::{Duration, Instant};

use super::representation::{combine_evidence, raw_forge_draft, require_public_capture_evidence};
use super::{
    acquired_digest, execute_ctx_http_get, parse_http_url, resolve_target_url,
    sanitize_diagnostic_origin, sha256_hex, verify_acquired_digest, AcquiredPage,
    AcquiredRepresentation, ContentOutcome, FetchError, FetchOptions, FetchOutput,
    PendingPdfCacheCommit, ProjectionRecipe,
};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose};
use crate::context::RuntimeContext;
use crate::extract::{self, ParsedHtml};
use crate::policy::classify::{classify_rendered_html, detect_interstitial_challenge_typed};
use crate::policy::page_cache::{
    now_unix_secs, AcceptClass, CachedPageEntry, PublicCaptureRefusal, Refresh304Outcome,
};
use crate::policy::{
    classify_response_with_headers, is_markdown_content_type, is_mirror_acceptable_content_type,
    parse_markdown_link_header, parse_retry_after_secs, plan_strategy, BlockReason,
    EscalationBackend, PageCacheKey, PrimaryTransport, RawSourceCandidate, RawSourceKind,
    RenderMode, ResponseClassification, SiteCache, SourceMode,
};
use crate::transport::cdp::{CdpRenderOptions, CdpRenderResult, CdpRenderer};
use crate::transport::cef::{CefRenderOptions, CefRenderResult, CefRenderer};
use crate::transport::{
    is_retryable_network_error, transport_error_kind, DiagnosticHeaders, HttpCacheEvidence,
    PublicCaptureDisallowedError, RequestHeaderOptions, ResponseTooLargeError, TransportClient,
    TransportErrorKind, DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
};

#[derive(Clone, Copy)]
pub(super) enum AcquisitionMode<'a> {
    Standard,
    StaticReveal,
    PublicEvidenceCapture { robots_client: &'a TransportClient },
}

impl AcquisitionMode<'_> {
    fn is_public_capture(self) -> bool {
        matches!(self, Self::PublicEvidenceCapture { .. })
    }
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

fn map_acquisition_error(url: &str, error: anyhow::Error, limit: usize) -> FetchError {
    match error.downcast::<FetchError>() {
        Ok(error) => error,
        Err(error) => map_transport_error(url, error, limit),
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_acquisition_get(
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
            combine_evidence(&mut response.cache_evidence, &evidence);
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

pub(super) fn reject_probe_challenge(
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
    let html = response.is_html()
        || extract::has_positive_html_prefix(&response.body, response.content_type.as_deref());
    if html || matches!(response.status, 403 | 429 | 503) {
        if let ResponseClassification::Challenge {
            status,
            block_reason,
            reason,
        } = classify_response_with_headers(
            response.status,
            html,
            None,
            Some(&response.final_url),
            &response.text(),
            &response.diagnostics,
            &mut None,
        ) {
            return Err(FetchError::Challenge {
                url: response.final_url.clone(),
                status,
                block_reason,
                reason,
            });
        }
    }
    Ok(())
}

fn probe_is_binary_or_html(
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

fn is_terminal_acquisition_error(error: &anyhow::Error, evidence_capture: bool) -> bool {
    let kind = transport_error_kind(error);
    kind == Some(TransportErrorKind::ChallengeBlocked)
        || error
            .downcast_ref::<FetchError>()
            .is_some_and(|error| evidence_capture || matches!(error, FetchError::Challenge { .. }))
        || (evidence_capture && kind == Some(TransportErrorKind::PublicCaptureDisallowed))
}

fn capture_request_headers(options: &RequestHeaderOptions) -> RequestHeaderOptions {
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

fn blocked_capture_redirect() -> anyhow::Error {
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

fn page_cache_url_allowed(ctx: &RuntimeContext, target: &url::Url) -> bool {
    if crate::policy::page_cache::credential_query(target)
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    if crate::policy::is_local_or_private_host(host) {
        return ctx.config.allow_local_page_cache_for_tests;
    }
    super::PublicUrl::parse(ctx, target.as_str(), "url").is_ok()
}

fn page_cache_phase_a_eligible(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    render_mode: RenderMode,
    no_cache: bool,
    capture_axtree: bool,
) -> std::result::Result<bool, FetchError> {
    if ctx.is_authenticated()
        || no_cache
        || !matches!(render_mode, RenderMode::Auto | RenderMode::Cronet)
        || capture_axtree
        || ctx.config.proxy.is_some()
        || !page_cache_url_allowed(ctx, parsed)
    {
        return Ok(false);
    }
    Ok(ctx
        .web_bot_auth_signer_for_url(parsed)
        .map_err(FetchError::Transport)?
        .is_none())
}

async fn check_cached_robots(
    ctx: &RuntimeContext,
    entry: &crate::policy::page_cache::CachedPageEntry,
    fallback_host: &str,
    respect_robots: bool,
    public_only: bool,
) -> std::result::Result<(), FetchError> {
    if public_only {
        for candidate in [
            Some(&entry.request_url),
            Some(&entry.final_url),
            entry.extract_base_url.as_ref(),
        ]
        .into_iter()
        .flatten()
        .chain(&entry.redirect_urls)
        {
            ensure_public_only_url(&parse_http_url(candidate)?)?;
        }
    }
    if !respect_robots {
        return Ok(());
    }
    let fresh_since = Some(Instant::now());
    let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
    for candidate in std::iter::once(entry.request_url.as_str())
        .chain(entry.redirect_urls.iter().map(String::as_str))
        .chain(std::iter::once(entry.final_url.as_str()))
        .chain(entry.extract_base_url.as_deref())
    {
        if !ctx
            .robots
            .is_allowed_since(&robots_client, candidate, public_only, fresh_since)
            .await
        {
            let host = url::Url::parse(candidate)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| fallback_host.to_string());
            return Err(FetchError::RobotsDisallowed {
                host,
                url: candidate.to_string(),
            });
        }
    }
    Ok(())
}

fn cached_entry_to_acquired_page(
    entry: CachedPageEntry,
    acquired_sha256: Option<String>,
) -> AcquiredPage {
    let extract_base_url = entry
        .extract_base_url
        .as_deref()
        .and_then(|s| url::Url::parse(s).ok());
    AcquiredPage {
        cache_evidence: None,
        body: entry.body,
        acquired_sha256,
        final_url: entry.final_url,
        extract_base_url,
        status_code: entry.status_code,
        content_type: entry.content_type,
        strategy: entry.strategy,
        content_outcome: ContentOutcome::Complete,
        escalated: false,
        cached: true,
        warning: None,
        parsed: None,
        axtree_text: None,
        imperative_tools: Vec::new(),
        capture_meta: Default::default(),
        pending_pdf_cache: None,
        mirror_metadata: entry.mirror_metadata,
        navigational_links: entry
            .navigational_links
            .unwrap_or_default()
            .into_iter()
            .filter_map(|link| Some((url::Url::parse(&link.0).ok()?, link.1, link.2)))
            .collect(),
    }
}

fn cache_navigation(
    navigational_links: &super::NavigationLinks,
) -> crate::policy::page_cache::CachedNavigationLinks {
    navigational_links
        .iter()
        .filter(|(url, _, _)| !crate::policy::page_cache::credential_query(url))
        .map(|(url, title, priority)| {
            crate::policy::page_cache::CachedLink(url.to_string(), title.clone(), *priority)
        })
        .collect()
}

// HTML contributes metadata and navigation only until its own freshness ends.
// A Markdown validator cannot extend the lifetime of either.
fn html_covers_markdown(html: &HttpCacheEvidence, markdown: &HttpCacheEvidence, now: u64) -> bool {
    let expiry = |ev: &HttpCacheEvidence| {
        crate::policy::page_cache::evaluate_admission_expiry(
            ev,
            200,
            ContentOutcome::Complete,
            0,
            ev.etag.as_deref(),
            ev.last_modified.as_deref(),
            now,
        )
    };
    matches!((expiry(html), expiry(markdown)), (Some(h), Some(m)) if h > now && h >= m)
}

fn can_admit_final_urls(
    ctx: &RuntimeContext,
    final_url: &str,
    extract_base_url: Option<&url::Url>,
) -> bool {
    let Ok(parsed_final) = url::Url::parse(final_url) else {
        return false;
    };
    if !page_cache_url_allowed(ctx, &parsed_final) {
        return false;
    }
    if let Some(base) = extract_base_url {
        if !page_cache_url_allowed(ctx, base) {
            return false;
        }
    }
    true
}

fn evict_stale(
    ctx: &RuntimeContext,
    generation: Option<u64>,
    key: Option<&str>,
    stale: Option<&CachedPageEntry>,
) {
    if let (Some(generation), Some(key), Some(stale)) = (generation, key, stale) {
        let _ = ctx
            .page_cache
            .evict_if_matches(generation, key, stale.revision);
    }
}

fn revalidate_cached_page(
    ctx: &RuntimeContext,
    generation: u64,
    key: &str,
    stale: &CachedPageEntry,
    evidence: &crate::transport::HttpCacheEvidence,
    expected_sha256: Option<&str>,
) -> Result<Option<(CachedPageEntry, String)>, FetchError> {
    let digest = acquired_digest(&stale.body, expected_sha256);
    match ctx.page_cache.refresh_on_304_with_admission(
        generation,
        key,
        stale,
        evidence,
        now_unix_secs(),
        digest.is_ok(),
    ) {
        Ok(Refresh304Outcome::Refreshed(entry)) => digest.map(|digest| Some((*entry, digest))),
        Ok(Refresh304Outcome::AdmissionDeclined) => {
            digest.map(|_| unreachable!("refresh declined after a successful digest check"))
        }
        Ok(Refresh304Outcome::Unusable) | Err(_) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn try_fetch_raw_source(
    ctx: &RuntimeContext,
    requested_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    discovered_links: Option<&mut super::NavigationLinks>,
) -> Result<Option<FetchOutput>, FetchError> {
    let Some(representation) = acquire_raw_source(
        ctx,
        None,
        requested_url,
        effective_url,
        candidate,
        options,
        authorized_origin,
        AcquisitionMode::Standard,
    )
    .await?
    else {
        return Ok(None);
    };
    raw_source_output(
        ctx,
        representation,
        &candidate.filename,
        effective_url,
        options,
        authorized_origin,
        start,
        discovered_links,
    )
    .await
    .map(Some)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_raw_source(
    ctx: &RuntimeContext,
    override_client: Option<&TransportClient>,
    original_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    mode: AcquisitionMode<'_>,
) -> Result<Option<AcquiredRepresentation>, FetchError> {
    let evidence_capture = mode.is_public_capture();
    // Spec §4.1: skip off-origin raw-source rewrites before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&candidate.raw_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    let raw_str = candidate.raw_url.as_str();
    if evidence_capture {
        validate_capture_url(&candidate.raw_url, options.public_only)?;
    }
    if !evidence_capture && options.respect_robots {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        if !ctx
            .robots
            .is_allowed_with_policy(&robots_client, raw_str, options.public_only)
            .await
        {
            return Ok(None);
        }
    }

    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let max_bytes = if evidence_capture {
        max_bytes.min(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES)
    } else {
        max_bytes
    };
    let cache_eligible = !evidence_capture
        && !crate::policy::page_cache::credential_query(effective_url)
        && url::Url::parse(original_url)
            .is_ok_and(|u| !crate::policy::page_cache::credential_query(&u))
        && page_cache_phase_a_eligible(
            ctx,
            &candidate.raw_url,
            options.render,
            options.no_cache,
            false,
        )?;
    if options.public_only {
        ensure_public_only_url(&candidate.raw_url)?;
    }
    let cache_key =
        cache_eligible.then(|| PageCacheKey::build(&candidate.raw_url, AcceptClass::Raw).key_hex());
    let mut cache_gen = None;
    let mut observed_revision = None;
    let mut stale_entry = None;

    if let Some(ref key_hex) = cache_key {
        let now = crate::policy::page_cache::now_unix_secs();
        let (lookup, gen, revision) = ctx.page_cache.lookup_for_acquisition(key_hex, now);
        observed_revision = revision;
        cache_gen = Some(gen);
        match lookup {
            crate::policy::PageCacheLookup::Fresh(entry)
                if entry.replay_allowed(options.public_only, options.respect_robots) =>
            {
                check_cached_robots(
                    ctx,
                    &entry,
                    candidate.raw_url.host_str().unwrap_or(""),
                    options.respect_robots,
                    options.public_only,
                )
                .await?;
                if entry.body.len() <= max_bytes {
                    let digest = acquired_digest(&entry.body, options.expected_sha256.as_deref())?;
                    return Ok(Some(raw_representation(
                        original_url,
                        effective_url,
                        candidate,
                        entry.body,
                        entry.final_url,
                        entry.status_code,
                        entry.content_type,
                        digest,
                        Default::default(),
                        true,
                    )));
                }
            }
            crate::policy::PageCacheLookup::Stale(entry)
                if entry.replay_allowed(options.public_only, options.respect_robots) =>
            {
                check_cached_robots(
                    ctx,
                    &entry,
                    candidate.raw_url.host_str().unwrap_or(""),
                    options.respect_robots,
                    options.public_only,
                )
                .await?;
                stale_entry = Some(entry);
            }
            _ => {}
        }
    }

    let sent_validators = stale_entry
        .as_ref()
        .is_some_and(|e| e.etag.is_some() || e.last_modified.is_some());
    let req_opts = RequestHeaderOptions {
        stateless_anonymous: cache_eligible,
        public_only: options.public_only,
        disable_redirects: sent_validators,
        if_none_match: stale_entry.as_ref().and_then(|e| e.etag.clone()),
        if_modified_since: stale_entry.as_ref().and_then(|e| e.last_modified.clone()),
        ..Default::default()
    };
    let req_url = stale_entry
        .as_ref()
        .map(|e| e.representation_url())
        .unwrap_or(raw_str);
    let evict_raw_stale =
        || evict_stale(ctx, cache_gen, cache_key.as_deref(), stale_entry.as_ref());
    let map_raw_error = |err| {
        let error = map_acquisition_error(raw_str, err, max_bytes);
        if matches!(error, FetchError::Challenge { .. }) {
            evict_raw_stale();
        }
        error
    };
    let lazy_client;
    let client = match override_client {
        Some(c) => c,
        None => {
            lazy_client = ctx.client().map_err(FetchError::Transport)?;
            &lazy_client
        }
    };
    let mut resp = match execute_acquisition_get(
        ctx,
        client,
        req_url,
        ctx.config.timeout,
        max_bytes,
        &req_opts,
        authorized_origin,
        mode,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            if is_terminal_acquisition_error(&err, evidence_capture) {
                return Err(map_raw_error(err));
            }
            if (ctx.is_authenticated() || options.public_only)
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

    if let Some(stale) = &stale_entry {
        resp.cache_evidence
            .redirect_urls
            .splice(..0, stale.redirect_urls.iter().cloned());
    }
    let mut skip_cache_admit = false;
    if sent_validators && (resp.status == 304 || matches!(resp.status, 301 | 302 | 303 | 307 | 308))
    {
        if resp.status == 304 && resp.final_url == req_url {
            if let (Some(stale), Some(key_hex), Some(gen)) =
                (stale_entry.as_ref(), cache_key.as_ref(), cache_gen)
            {
                if let Some((refreshed, digest)) = revalidate_cached_page(
                    ctx,
                    gen,
                    key_hex,
                    stale,
                    &resp.cache_evidence,
                    options.expected_sha256.as_deref(),
                )? {
                    check_cached_robots(
                        ctx,
                        &refreshed,
                        candidate.raw_url.host_str().unwrap_or(""),
                        options.respect_robots,
                        options.public_only,
                    )
                    .await?;
                    if refreshed.body.len() <= max_bytes {
                        return Ok(Some(raw_representation(
                            original_url,
                            effective_url,
                            candidate,
                            refreshed.body,
                            refreshed.final_url,
                            200,
                            refreshed.content_type,
                            digest,
                            Default::default(),
                            true,
                        )));
                    }
                }
            }
        }
        // Unconditional retry when 304 invalidated/raced or conditional request redirected.
        // If a 304 refresh lost a revision/eviction race, skip cache admission on the retry
        // so it can never overwrite the winning revision or resurrect an evicted entry.
        if resp.status == 304 {
            skip_cache_admit = true;
        }
        // Keep the revision for CAS eviction if the replacement disqualifies caching.
        let uncond_opts = RequestHeaderOptions {
            stateless_anonymous: cache_eligible,
            public_only: options.public_only,
            ..Default::default()
        };
        resp = match execute_acquisition_get(
            ctx,
            client,
            raw_str,
            ctx.config.timeout,
            max_bytes,
            &uncond_opts,
            authorized_origin,
            mode,
        )
        .await
        {
            Ok(mut r) => {
                combine_evidence(&mut r.cache_evidence, &resp.cache_evidence);
                r
            }
            Err(err) if is_terminal_acquisition_error(&err, evidence_capture) => {
                return Err(map_raw_error(err));
            }
            Err(_) => return Ok(None),
        };
    }

    let binary_or_html =
        probe_is_binary_or_html(&resp, evidence_capture).inspect_err(|_| evict_raw_stale())?;
    if !evidence_capture && options.respect_robots && resp.final_url != raw_str {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        if !ctx
            .robots
            .is_allowed_with_policy(&robots_client, &resp.final_url, options.public_only)
            .await
        {
            return Err(FetchError::RobotsDisallowed {
                host: url::Url::parse(&resp.final_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_else(|| candidate.raw_url.host_str().unwrap_or("").to_string()),
                url: resp.final_url,
            });
        }
    }

    let fresh_digest = evidence_capture.then(|| sha256_hex(&resp.body));
    let usable = resp.status < 400 && !resp.is_html() && !binary_or_html;
    let now = now_unix_secs();
    let can_store = cache_eligible
        && usable
        && can_admit_final_urls(ctx, &resp.final_url, None)
        && ctx.page_cache.can_admit_store(
            resp.status,
            ContentOutcome::Complete,
            resp.body.len(),
            &resp.cache_evidence,
            now,
        );
    if !can_store {
        evict_stale(ctx, cache_gen, cache_key.as_deref(), stale_entry.as_ref());
    }
    if !usable {
        return Ok(None);
    }

    let digest = verify_acquired_digest(
        fresh_digest.unwrap_or_else(|| sha256_hex(&resp.body)),
        options.expected_sha256.as_deref(),
    )?;
    if can_store && !skip_cache_admit {
        if let (Some(key_hex), Some(gen)) = (cache_key.as_ref(), cache_gen) {
            ctx.page_cache.commit_or_evict(
                gen,
                key_hex,
                observed_revision.map(|rev| (key_hex.as_str(), rev)),
                crate::policy::PageCacheStoreInput {
                    request_url: candidate.raw_url.to_string(),
                    final_url: resp.final_url.clone(),
                    extract_base_url: None,
                    navigational_links: None,
                    status_code: resp.status,
                    content_type: resp.content_type.clone(),
                    strategy: "raw_source".to_string(),
                    content_outcome: ContentOutcome::Complete,
                    body: &resp.body,
                },
                &resp.cache_evidence,
                now,
                &digest,
                None,
            );
        }
    }

    Ok(Some(raw_representation(
        original_url,
        effective_url,
        candidate,
        resp.body,
        resp.final_url,
        resp.status,
        resp.content_type,
        digest,
        resp.cache_evidence,
        false,
    )))
}

#[allow(clippy::too_many_arguments)]
fn raw_representation(
    requested_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    raw_bytes: Vec<u8>,
    raw_url: String,
    status_code: u16,
    content_type: Option<String>,
    acquired_sha256: String,
    cache_evidence: crate::transport::HttpCacheEvidence,
    cached: bool,
) -> AcquiredRepresentation {
    let final_url = effective_url.to_string();
    let recipe = match candidate.kind {
        RawSourceKind::StructuredData(format) => ProjectionRecipe::StructuredData {
            content_type: Some(super::representation::data_content_type(
                format,
                content_type.as_deref(),
            )),
            base_url: Some(raw_url.clone()),
        },
        RawSourceKind::Code { language } if !is_markdown_content_type(content_type.as_deref()) => {
            ProjectionRecipe::RawForgeCode {
                filename: candidate.filename.clone(),
                language: language.map(str::to_owned),
            }
        }
        _ => ProjectionRecipe::RawForgeMarkdown {
            raw_url: raw_url.clone(),
            logical_url: final_url.clone(),
        },
    };
    AcquiredRepresentation {
        raw_bytes,
        acquired_sha256,
        requested_url: requested_url.to_owned(),
        representation_url: (raw_url != final_url).then_some(raw_url),
        final_url,
        status_code,
        content_type,
        strategy: "raw_source".into(),
        content_outcome: ContentOutcome::Complete,
        cache_evidence,
        recipe,
        navigational_links: Vec::new(),
        pending_pdf_cache: None,
        cached,
    }
}

#[allow(clippy::too_many_arguments)]
async fn raw_source_output(
    ctx: &RuntimeContext,
    representation: AcquiredRepresentation,
    filename: &str,
    effective_url: &url::Url,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    discovered_links: Option<&mut super::NavigationLinks>,
) -> Result<FetchOutput, FetchError> {
    let raw_final_url = super::parse_http_url(
        representation
            .representation_url
            .as_deref()
            .unwrap_or(&representation.final_url),
    )?;
    if let Some(links) = discovered_links {
        if matches!(
            representation.recipe,
            ProjectionRecipe::RawForgeMarkdown { .. }
        ) {
            let body = extract::decode_text_bytes(
                &representation.raw_bytes,
                representation.content_type.as_deref(),
            );
            *links = super::extract_markdown_links_with_titles(&body, effective_url);
        }
    }
    if !representation.cached {
        ctx.site_cache.record(
            &SiteCache::key(effective_url),
            ctx.primary_transport_name(),
            start.elapsed().as_millis() as u64,
        );
    }
    let mut draft = raw_forge_draft(
        &representation.raw_bytes,
        &representation.recipe,
        representation.content_type.as_deref(),
        &options.extract,
    )?;
    let document = &mut draft.document;
    if ctx.is_authenticated() {
        super::sanitize_authenticated_extraction_warning(document);
    }
    document.filter_resources(&options.extract.resource_kinds);
    let missing_resources = super::enrich_document_resources(
        ctx,
        &raw_final_url,
        authorized_origin,
        &mut document.content,
        &mut document.resources,
        &mut document.warning,
        options,
    )
    .await?;
    let mut extracted = draft.finish(
        &options.extract,
        false,
        options.tools == super::ToolPolicy::Manifest,
        ctx.is_authenticated(),
    );
    super::merge_warning(
        &mut extracted.warning,
        super::missing_resources_warning(&missing_resources, ctx.is_authenticated()),
    );
    extracted.title = extracted.title.or_else(|| Some(filename.to_owned()));
    Ok(FetchOutput::from_document(
        &representation.requested_url,
        representation.final_url,
        Some(raw_final_url.into()),
        representation.status_code,
        representation.content_type,
        representation.strategy,
        ContentOutcome::Complete,
        representation.acquired_sha256,
        false,
        representation.cached,
        start,
        extracted,
    ))
}

struct MarkdownMirror {
    self_request: bool,
    lookup: Option<(String, u64, Option<u64>)>,
    cached: bool,
    body: Vec<u8>,
    content_type: Option<String>,
    url: url::Url,
    cache_evidence: crate::transport::HttpCacheEvidence,
    fresh_digest: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn fetch_validated_mirror(
    ctx: &RuntimeContext,
    client: &TransportClient,
    mirror_url: url::Url,
    authorized_origin: Option<&CanonicalOrigin>,
    respect_robots: bool,
    max_bytes: usize,
    allow_plain_text: bool,
    self_request: bool,
    stateless_anonymous: bool,
    public_only: bool,
    mode: AcquisitionMode<'_>,
) -> Result<Option<MarkdownMirror>, FetchError> {
    let evidence_capture = mode.is_public_capture();
    if evidence_capture {
        validate_capture_url(&mirror_url, public_only)?;
    } else if public_only && ensure_public_only_url(&mirror_url).is_err() {
        return Ok(None);
    }
    // Spec §4.1: skip off-origin Markdown mirrors before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&mirror_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    let mut mirror_lookup = None;
    if stateless_anonymous
        && !evidence_capture
        && page_cache_phase_a_eligible(ctx, &mirror_url, RenderMode::Cronet, false, false)?
    {
        let key = PageCacheKey::build(&mirror_url, AcceptClass::MarkdownNegotiate).key_hex();
        let (lookup, generation, revision) =
            ctx.page_cache.lookup_for_acquisition(&key, now_unix_secs());
        mirror_lookup = Some((key, generation, revision));
        if let crate::policy::PageCacheLookup::Fresh(entry) = lookup {
            if entry.replay_allowed(public_only, respect_robots)
                && entry.strategy == "markdown_negotiated"
                && entry.body.len() <= max_bytes
                && entry.final_url == mirror_url.as_str()
                && (is_markdown_content_type(entry.content_type.as_deref())
                    || (allow_plain_text
                        && is_mirror_acceptable_content_type(entry.content_type.as_deref())))
                && !extract::has_positive_html_prefix(&entry.body, entry.content_type.as_deref())
                && !extract::decode_text_bytes_cow(&entry.body, entry.content_type.as_deref())
                    .trim()
                    .is_empty()
            {
                check_cached_robots(
                    ctx,
                    &entry,
                    mirror_url.host_str().unwrap_or(""),
                    respect_robots,
                    public_only,
                )
                .await?;
                return Ok(Some(MarkdownMirror {
                    self_request,
                    lookup: None,
                    cached: true,
                    url: mirror_url,
                    body: entry.body,
                    content_type: entry.content_type,
                    // Never renew a cached mirror's TTL via the HTML alias.
                    cache_evidence: Default::default(),
                    fresh_digest: None,
                }));
            }
        }
    }
    let mut current_mirror = mirror_url.clone();
    let mut previous_mirror_evidence = None;
    let mut resp = None;
    for hop in 0..=10usize {
        if public_only && ensure_public_only_url(&current_mirror).is_err() {
            return Err(FetchError::Transport(anyhow::Error::new(
                crate::transport::TransportError::new(
                    TransportErrorKind::RedirectBlocked,
                    format!("blocked non-public mirror URL: {current_mirror}"),
                ),
            )));
        }
        if !evidence_capture && respect_robots {
            let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
            if !ctx
                .robots
                .is_allowed_with_policy(&robots_client, current_mirror.as_str(), public_only)
                .await
            {
                return Ok(None);
            }
        }
        let req_opts = RequestHeaderOptions {
            accept_markdown: true,
            stateless_anonymous,
            public_only,
            disable_redirects: true,
            ..Default::default()
        };
        let mut hop_resp = match execute_acquisition_get(
            ctx,
            client,
            current_mirror.as_str(),
            ctx.config.timeout,
            max_bytes,
            &req_opts,
            authorized_origin,
            mode,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                if is_terminal_acquisition_error(&err, evidence_capture) {
                    return Err(map_acquisition_error(
                        current_mirror.as_str(),
                        err,
                        max_bytes,
                    ));
                }
                // Propagate authenticated/public-only policy failures distinctly from optional mirror 404s.
                if (ctx.is_authenticated() || public_only)
                    && matches!(
                        transport_error_kind(&err),
                        Some(TransportErrorKind::RedirectBlocked | TransportErrorKind::LoadError)
                    )
                {
                    return Err(map_transport_error(current_mirror.as_str(), err, max_bytes));
                }
                return Ok(None);
            }
        };
        if let Some(previous) = previous_mirror_evidence.take() {
            combine_evidence(&mut hop_resp.cache_evidence, &previous);
        }
        if matches!(hop_resp.status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = hop_resp.location_header.as_deref() else {
                return Ok(None);
            };
            if self_request || hop >= 10 {
                return Ok(None);
            }
            let Some(next_url) = current_mirror
                .join(loc)
                .ok()
                .or_else(|| url::Url::parse(loc).ok())
            else {
                return Ok(None);
            };
            if !crate::policy::is_safe_redirect_url(&mirror_url, &next_url) {
                return Ok(None);
            }
            // A redirect changes the independent representation key. Observe the
            // destination revision before fetching it, never at commit time.
            if let Some((old_key, generation, revision)) = mirror_lookup.take() {
                if let Some(rev) = revision {
                    let _ = ctx.page_cache.evict_if_matches(generation, &old_key, rev);
                }
                if page_cache_phase_a_eligible(ctx, &next_url, RenderMode::Cronet, false, false)? {
                    let key =
                        PageCacheKey::build(&next_url, AcceptClass::MarkdownNegotiate).key_hex();
                    let (_, next_gen, revision) =
                        ctx.page_cache.lookup_for_acquisition(&key, now_unix_secs());
                    if next_gen == generation {
                        mirror_lookup = Some((key, generation, revision));
                    }
                }
            }
            if hop == 0 {
                hop_resp
                    .cache_evidence
                    .redirect_urls
                    .push(mirror_url.to_string());
            }
            hop_resp
                .cache_evidence
                .redirect_urls
                .push(next_url.to_string());
            previous_mirror_evidence = Some(hop_resp.cache_evidence);
            current_mirror = next_url;
            continue;
        }
        resp = Some(hop_resp);
        break;
    }
    let Some(resp) = resp else {
        return Ok(None);
    };
    let evict_mirror = || {
        if let Some((key, generation, Some(revision))) = &mirror_lookup {
            let _ = ctx.page_cache.evict_if_matches(*generation, key, *revision);
        }
    };
    let fresh_digest = evidence_capture.then(|| sha256_hex(&resp.body));
    let binary_or_html = probe_is_binary_or_html(&resp, true).inspect_err(|_| evict_mirror())?;
    let mime_ok = if allow_plain_text {
        !resp.is_html() && is_mirror_acceptable_content_type(resp.content_type.as_deref())
    } else {
        is_markdown_content_type(resp.content_type.as_deref())
    };
    if resp.status != 200
        || !mime_ok
        || binary_or_html
        || extract::decode_text_bytes_cow(&resp.body, resp.content_type.as_deref())
            .trim()
            .is_empty()
    {
        evict_mirror();
        return Ok(None);
    }
    Ok(Some(MarkdownMirror {
        self_request,
        lookup: mirror_lookup,
        cached: false,
        url: url::Url::parse(&resp.final_url).unwrap_or(current_mirror),
        body: resp.body,
        content_type: resp.content_type,
        cache_evidence: resp.cache_evidence,
        fresh_digest,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn try_fetch_markdown_mirror(
    ctx: &RuntimeContext,
    client: &TransportClient,
    requested: &url::Url,
    final_url: &str,
    advertised: Option<url::Url>,
    already_negotiated: bool,
    source_mode: SourceMode,
    respect_robots: bool,
    max_bytes: usize,
    authorized_origin: Option<&CanonicalOrigin>,
    stateless_anonymous: bool,
    public_only: bool,
    mode: AcquisitionMode<'_>,
) -> Result<Option<MarkdownMirror>, FetchError> {
    let mut final_url_parsed = url::Url::parse(final_url).unwrap_or_else(|_| requested.clone());
    final_url_parsed.set_fragment(None);

    if let Some(mut mirror_url) = advertised {
        mirror_url.set_fragment(None);
        let self_request = mirror_url == final_url_parsed;
        if self_request && (already_negotiated || source_mode != SourceMode::Auto) {
            return Ok(None);
        }
        return fetch_validated_mirror(
            ctx,
            client,
            mirror_url,
            authorized_origin,
            respect_robots,
            max_bytes,
            !self_request,
            self_request,
            stateless_anonymous,
            public_only,
            mode,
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
                client,
                probe,
                authorized_origin,
                respect_robots,
                max_bytes,
                false,
                false,
                stateless_anonymous,
                public_only,
                mode,
            )
            .await;
        }
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_page(
    ctx: &RuntimeContext,
    override_client: Option<&TransportClient>,
    parsed: &url::Url,
    render_mode: RenderMode,
    source_mode: SourceMode,
    wait_for_selector: Option<&str>,
    respect_robots: bool,
    capture_axtree: bool,
    reveal: crate::extract::RevealPolicy,
    scroll_steps: usize,
    no_cache: bool,
    public_only: bool,
    authorized_origin: Option<&CanonicalOrigin>,
    collect_links: bool,
    expected_sha256: Option<&str>,
    mode: AcquisitionMode<'_>,
) -> std::result::Result<AcquiredPage, FetchError> {
    let evidence_capture = mode.is_public_capture();
    let static_probe = matches!(mode, AcquisitionMode::StaticReveal);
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
    let mut effective_accept_markdown = source_mode == SourceMode::Negotiate
        || (source_mode == SourceMode::Auto && rule.is_some_and(|r| r.accept_markdown));
    let cache_eligible = !evidence_capture
        && page_cache_phase_a_eligible(ctx, parsed, render_mode, no_cache, capture_axtree)?;
    let html_key = PageCacheKey::build(parsed, AcceptClass::Html).key_hex();
    let cache_key = cache_eligible.then(|| {
        if effective_accept_markdown {
            PageCacheKey::build(parsed, AcceptClass::MarkdownNegotiate).key_hex()
        } else {
            html_key.clone()
        }
    });
    let lookup = cache_key
        .as_ref()
        .map(|key| ctx.page_cache.lookup_for_acquisition(key, now_unix_secs()));
    let compatible = |entry: &CachedPageEntry| {
        entry.replay_allowed(public_only, respect_robots)
            && (source_mode == SourceMode::Literal
                || entry.markdown_discovery_checked
                || entry.strategy == "markdown_mirror"
                || entry.strategy == "markdown_negotiated"
                || entry.strategy == "pdf")
            && (entry.strategy != "markdown_mirror"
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
    let cef_available = !evidence_capture && !public_only && ctx.cef.is_available();
    let cdp_renderer = if evidence_capture || public_only {
        None
    } else {
        ctx.cdp_renderer()
    };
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
            &site_key,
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
            Ok(cef_res) => return classify_cef_result(ctx, url_str, start, cef_res, false),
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
    let mut cache_gen = None;
    let mut observed_revision = None;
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
            crate::policy::PageCacheLookup::Stale(entry) if compatible(&entry) => {
                check_cached_robots(ctx, &entry, host, respect_robots, public_only).await?;
                if probe_pin.is_none_or(|pin| sha256_hex(&entry.body).eq_ignore_ascii_case(pin)) {
                    stale_entry = Some(entry);
                }
            }
            _ => {}
        }
    }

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
        "reqwest"
    } else {
        client.transport_name()
    };
    let mut current_url = stale_entry
        .as_ref()
        .map(|e| e.representation_url().to_string())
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
        is_structured_data,
        raw_body,
        fresh_digest,
        mut parsed_html,
    ) = {
        const MAX_META_REFRESH_HOPS: usize = 3;
        let mut hop = 0usize;
        let mut conditional_redirects = 0usize;
        loop {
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
                    .is_some_and(|e| e.representation_url() == current_url);
            let mut req_opts = RequestHeaderOptions {
                accept_markdown: effective_accept_markdown,
                stateless_anonymous: cache_eligible,
                public_only,
                force_http1: used_http1_fallback,
                disable_redirects: send_validators,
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
                                reject_probe_challenge(&h1_resp)?;
                                if cfg!(feature = "cronet")
                                    && plan.escalation == EscalationBackend::None
                                    && matches!(h1_resp.status, 403 | 429 | 503)
                                {
                                    return Err(map_acquisition_error(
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
                                if let Some(escalated) = try_network_error_browser_escalation(
                                    ctx,
                                    plan.escalation,
                                    cdp_renderer.as_deref(),
                                    &site_key,
                                    start,
                                    &current_url,
                                    effective_selector,
                                    capture_axtree,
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
            let mut content_type = resp.content_type.clone();
            let link_header = resp.link_header.clone();
            let location_header = resp.location_header.clone();
            let diagnostics = resp.diagnostics.clone();
            let mut cache_evidence = resp.cache_evidence.clone();
            cache_evidence.markdown_discovery_checked = source_mode != SourceMode::Literal;
            combine_evidence(&mut cache_evidence, &previous_network_evidence);
            previous_network_evidence = cache_evidence.clone();

            if send_validators && matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = location_header.as_deref() {
                    if conditional_redirects < 10 {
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
                        if !crate::policy::is_safe_redirect_url(parsed, &target)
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
                            let robots_client =
                                ctx.robots_client().map_err(FetchError::Transport)?;
                            if !ctx
                                .robots
                                .is_allowed_with_policy(
                                    &robots_client,
                                    target.as_str(),
                                    public_only,
                                )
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
                        conditional_redirects += 1;
                        retried_unconditional = true;
                        current_url = target.into();
                        continue;
                    }
                }
            }

            if status == 304 && send_validators {
                if final_url == current_url {
                    if let (Some(stale), Some(key_hex), Some(gen)) =
                        (stale_entry.as_ref(), cache_key.as_ref(), cache_gen)
                    {
                        if let Some((refreshed, digest)) = revalidate_cached_page(
                            ctx,
                            gen,
                            key_hex,
                            stale,
                            &cache_evidence,
                            expected_sha256.or(probe_pin),
                        )? {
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
            if status < 400 {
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
                        evict_stale(ctx, cache_gen, cache_key.as_deref(), stale_entry.as_ref());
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
                        axtree_text: None,
                        imperative_tools: Vec::new(),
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
            if status == 200 && is_html && hop < MAX_META_REFRESH_HOPS {
                let body = extract::decode_text_bytes_cow(&raw_body, content_type.as_deref());
                if extract::dom::may_contain_meta_refresh(&body) {
                    if let ResponseClassification::Challenge {
                        status,
                        block_reason,
                        reason,
                    } = classify_response_with_headers(
                        status,
                        true,
                        Some(url_str),
                        Some(&final_url),
                        &body,
                        &diagnostics,
                        &mut parsed_html,
                    ) {
                        return Err(FetchError::Challenge {
                            url: final_url,
                            status,
                            block_reason,
                            reason,
                        });
                    }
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
                        if let Some(auth_origin) = authorized_origin {
                            if auth_origin.scheme() == "https" && next_url.scheme() != "https" {
                                return Err(FetchError::Transport(anyhow::Error::new(
                                    crate::transport::TransportError::new(
                                        TransportErrorKind::RedirectBlocked,
                                        "blocked https-to-http meta-refresh downgrade",
                                    ),
                                )));
                            }
                            if CanonicalOrigin::from_url(&next_url).ok().as_ref()
                                != Some(auth_origin)
                            {
                                drop(body);
                                break (
                                    status,
                                    final_url,
                                    content_type,
                                    link_header,
                                    diagnostics,
                                    cache_evidence,
                                    is_html,
                                    is_structured_data,
                                    raw_body,
                                    fresh_digest,
                                    parsed_html,
                                );
                            }
                        }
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

            break (
                status,
                final_url,
                content_type,
                link_header,
                diagnostics,
                cache_evidence,
                is_html,
                is_structured_data,
                raw_body,
                fresh_digest,
                parsed_html,
            );
        }
    };
    let body = if is_structured_data {
        let prefix_len = raw_body.len().min(64 * 1024);
        extract::decode_text_bytes_cow(&raw_body[..prefix_len], content_type.as_deref())
    } else {
        extract::decode_text_bytes_cow(&raw_body, content_type.as_deref())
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
                    .get_or_insert_with(|| ParsedHtml::parse(&body))
                    .markdown_advertisement(&base, true)
            });
        advertised.is_none().then_some(html_key.as_str())
    } else {
        None
    };

    let record_network_page = |body: Vec<u8>,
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
                               admit_evidence: &crate::transport::HttpCacheEvidence|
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
            evict_stale(ctx, cache_gen, cache_key.as_deref(), stale_entry.as_ref());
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
                let stale = cache_key.as_deref().zip(observed_revision);
                ctx.page_cache.commit_or_evict(
                    gen,
                    key_hex,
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
                );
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
            axtree_text: None,
            imperative_tools: Vec::new(),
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
                );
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
                            .get_or_insert_with(|| ParsedHtml::parse(&body))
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
                    let html = parsed_html.get_or_insert_with(|| ParsedHtml::parse(&body));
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
                    combine_evidence(&mut combined, &cache_evidence);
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
                    )?;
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
                                    let _ = ctx.page_cache.evict_if_matches(gen, &key, rev);
                                }
                                return Ok(page);
                            }
                            ctx.page_cache.commit_or_evict(
                                gen,
                                &key,
                                revision.map(|rev| (key.as_str(), rev)),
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
                            );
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
        }
        ResponseClassification::JavaScriptShell { reason } => {
            let mut escalation_failure: Option<(&'static str, String)> = None;
            match plan.escalation {
                EscalationBackend::Cef => {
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
                        match try_cdp_escalation(
                            ctx,
                            cdp,
                            &site_key,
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
                axtree_text: None,
                imperative_tools: Vec::new(),
                capture_meta: Default::default(),
                pending_pdf_cache: None,
                mirror_metadata: None,
                navigational_links: Vec::new(),
            })
        }
        ResponseClassification::Blocked { status, reason } => {
            if reason == BlockReason::CookieWall {
                return Err(FetchError::Blocked {
                    url: final_url,
                    status,
                    reason,
                    detail: format_block_detail("cookies required", &diagnostics),
                });
            }
            // Preserve a challenge or HTTP error observed by the renderer.
            let render_failure = |backend: &str, err: FetchError| match err {
                FetchError::Challenge { .. } | FetchError::HttpError { .. } => err,
                _ => FetchError::Blocked {
                    url: final_url.clone(),
                    status,
                    reason,
                    detail: format_block_detail(
                        &format!("network blocked and {backend} escalation failed: {err}"),
                        &diagnostics,
                    ),
                },
            };
            match plan.escalation {
                EscalationBackend::Cef => {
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
                        match try_cdp_escalation(
                            ctx,
                            cdp,
                            &site_key,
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
        ResponseClassification::Challenge {
            status,
            block_reason,
            reason,
        } => Err(FetchError::Challenge {
            url: final_url,
            status,
            block_reason,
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
    site_key: &str,
    start: Instant,
    url: &str,
    wait_for_selector: Option<&str>,
    capture_axtree: bool,
) -> Option<std::result::Result<AcquiredPage, FetchError>> {
    let (backend, outcome) = match escalation {
        EscalationBackend::Cef => (
            "CEF",
            try_cef_escalation(ctx, site_key, start, url, wait_for_selector, None).await,
        ),
        EscalationBackend::Cdp => {
            let cdp = cdp_renderer?;
            (
                "CDP",
                try_cdp_escalation(
                    ctx,
                    cdp,
                    site_key,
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
            crate::log::warn!("network error and {} escalation failed: {}", backend, err);
            None
        }
    }
}

async fn try_cef_escalation(
    ctx: &RuntimeContext,
    site_key: &str,
    start: Instant,
    url: &str,
    wait_for_selector: Option<&str>,
    required_for: Option<&str>,
) -> RendererEscalation {
    match render_cef_checked(
        &ctx.cef,
        url,
        wait_for_selector,
        crate::extract::RevealPolicy::None,
        0,
        ctx.config.cef_timeout,
    )
    .await
    {
        Ok(cef_res) => {
            let result = classify_cef_result(ctx, url, start, cef_res, true);
            if wait_for_selector.is_none()
                && result
                    .as_ref()
                    .is_ok_and(|page| page.content_outcome == ContentOutcome::Complete)
            {
                ctx.site_cache.record_cef(
                    site_key,
                    start.elapsed().as_millis() as u64,
                    required_for,
                );
            }
            RendererEscalation::Completed(Box::new(result))
        }
        Err(err @ FetchError::CefUnavailable(_)) => RendererEscalation::Unavailable(err),
        Err(err) => RendererEscalation::RenderFailed(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_cdp_escalation(
    ctx: &RuntimeContext,
    cdp: &CdpRenderer,
    site_key: &str,
    start: Instant,
    url: &str,
    wait_for_selector: Option<&str>,
    capture_axtree: bool,
) -> RendererEscalation {
    match acquire_via_cdp(
        ctx,
        cdp,
        site_key,
        url,
        wait_for_selector,
        capture_axtree,
        crate::extract::RevealPolicy::None,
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
                    .record(site_key, "cdp_timeout", start.elapsed().as_millis() as u64);
            }
            RendererEscalation::RenderFailed(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_via_cdp(
    ctx: &RuntimeContext,
    cdp: &CdpRenderer,
    site_key: &str,
    url: &str,
    wait_for_selector: Option<&str>,
    capture_axtree: bool,
    reveal: crate::extract::RevealPolicy,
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
    if let Some((block_reason, reason)) = detect_interstitial_challenge_typed(&res.html) {
        return Err(challenge_error_from_cdp(res, block_reason, reason));
    }
    classify_cdp_result(ctx, site_key, url, start, res, escalated)
}

#[allow(clippy::too_many_arguments)]
fn classify_rendered_result(
    ctx: &RuntimeContext,
    site_key: Option<&str>,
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
    match classify_rendered_html(
        status_code,
        Some(requested_url),
        &final_url,
        &html,
        &mut parsed_html,
    ) {
        ResponseClassification::Ok => {
            let timing_ms = start.elapsed().as_millis() as u64;
            if let Some(key) = site_key.filter(|_| escalated) {
                ctx.site_cache.record(key, strategy, timing_ms);
            }
            Ok(AcquiredPage {
                cache_evidence: None,
                body: html.into_bytes(),
                acquired_sha256: None,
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
                pending_pdf_cache: None,
                mirror_metadata: None,
        navigational_links: Vec::new(),
            })
        }
        ResponseClassification::JavaScriptShell { reason } => Ok(AcquiredPage {
            cache_evidence: None,
            body: html.into_bytes(),
            acquired_sha256: None,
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
            pending_pdf_cache: None,
            mirror_metadata: None,
        navigational_links: Vec::new(),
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
        ResponseClassification::Challenge {
            status,
            block_reason,
            reason,
        } => Err(FetchError::Challenge {
            url: final_url,
            status,
            block_reason,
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
    if let Some((block_reason, reason)) = detect_interstitial_challenge_typed(&res.html) {
        return Err(FetchError::Challenge {
            url: res.final_url,
            status: 0,
            block_reason,
            reason,
        });
    }
    let content_type = res
        .content_type
        .filter(|c| extract::is_html_content_type(Some(c)))
        .or_else(|| Some("text/html".to_string()));
    let mut parsed_html = None;
    let empty_headers = DiagnosticHeaders::default();
    match classify_rendered_html(
        200,
        expected_origin,
        &res.final_url,
        &res.html,
        &mut parsed_html,
    ) {
        ResponseClassification::Ok => Ok(AcquiredPage {
            cache_evidence: None,
            body: res.html.into_bytes(),
            acquired_sha256: None,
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
            pending_pdf_cache: None,
            mirror_metadata: None,
        navigational_links: Vec::new(),
        }),
        ResponseClassification::JavaScriptShell { reason } => Ok(AcquiredPage {
            cache_evidence: None,
            body: res.html.into_bytes(),
            acquired_sha256: None,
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
            pending_pdf_cache: None,
            mirror_metadata: None,
        navigational_links: Vec::new(),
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
        ResponseClassification::Challenge {
            block_reason,
            reason,
            ..
        } => Err(FetchError::Challenge {
            url: res.final_url,
            status: 0,
            block_reason,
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
    site_key: &str,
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
        Some(site_key),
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

fn challenge_error_from_cdp(
    result: CdpRenderResult,
    block_reason: BlockReason,
    reason: String,
) -> FetchError {
    let status = if result.status_code != 0 {
        result.status_code
    } else {
        403
    };
    FetchError::Challenge {
        url: result.final_url,
        status,
        block_reason,
        reason,
    }
}

/// Reports whether a browser render error is a verdict about the target (or an unusable
/// request) that must surface as-is instead of falling back to unrendered network content.
fn is_non_fallback_render_error(err: &FetchError) -> bool {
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
    requested_url: &str,
    start: Instant,
    res: CefRenderResult,
    escalated: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    classify_rendered_result(
        ctx,
        None,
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
    reveal: crate::extract::RevealPolicy,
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
            if let Some((block_reason, reason)) = detect_interstitial_challenge_typed(&first.html) {
                return Err(challenge_error_from_cef(first, block_reason, reason));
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

    if let Some((block_reason, reason)) = detect_interstitial_challenge_typed(&result.html) {
        return Err(challenge_error_from_cef(result, block_reason, reason));
    }

    Ok(result)
}

fn challenge_error_from_cef(
    result: CefRenderResult,
    block_reason: BlockReason,
    reason: String,
) -> FetchError {
    let status = if result.status_code != 0 {
        result.status_code
    } else {
        403
    };
    FetchError::Challenge {
        url: result.final_url,
        status,
        block_reason,
        reason,
    }
}

pub(super) fn is_non_retryable_cef_error(err: &anyhow::Error) -> bool {
    if crate::transport::cef::cef_startup_failure_kind(err).is_some() {
        return true;
    }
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
    if let Some(challenge) = err.downcast_ref::<crate::transport::ChallengeTransportError>() {
        return FetchError::Challenge {
            url: challenge.url.clone(),
            status: challenge.status,
            block_reason: challenge.block_reason,
            reason: challenge.reason.clone(),
        };
    }
    if err.is::<PublicCaptureDisallowedError>() {
        return FetchError::Transport(err);
    }
    map_backend_error(url, err, max_response_bytes, FetchError::CefUnavailable)
}

fn map_cef_error(url: &str, err: anyhow::Error) -> FetchError {
    if err.is::<crate::transport::cef::CefSandboxError>() {
        return FetchError::CefUnavailable(err.to_string());
    }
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

#[cfg(test)]
mod evidence_tests {
    use super::*;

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
                        ctx.page_cache.current_generation(),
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
            ctx.site_cache.record(&site, "cdp", 10);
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
                ctx.page_cache.current_generation(),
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
        ctx.page_cache.commit_or_evict(
            ctx.page_cache.current_generation(),
            &key,
            None,
            crate::policy::PageCacheStoreInput {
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
            &evidence,
            now_unix_secs(),
            &sha256_hex(body),
            Some(crate::policy::page_cache::MirrorMetadata {
                title: Some("HTML plans".into()),
                author: Some("HTML Editor".into()),
                published_date: Some("2026-08-01".into()),
            }),
        );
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
        ctx.site_cache.record(&site, "cef", 1);
        let hint = ctx.site_cache.get(&site).unwrap();
        let key = PageCacheKey::build(&url, AcceptClass::Html).key_hex();
        let html =
            br#"<link rel="alternate" type="text/markdown" href="/plans.md"><main>Plans</main>"#;
        let now = now_unix_secs();
        assert!(ctx
            .page_cache
            .store(
                ctx.page_cache.current_generation(),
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
        ctx.site_cache.record_cef(&site, 1, Some(&key));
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

    #[test]
    fn cdp_learns_only_from_organic_escalation() {
        let state = crate::evidence::tests::StateDirectory::new();
        let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
            state_dir: state.path().to_owned(),
            ..Default::default()
        })
        .unwrap();
        let url = "https://example.org/docs/page";
        let key = SiteCache::key(&url::Url::parse(url).unwrap());
        for escalated in [false, true] {
            classify_rendered_result(&ctx,Some(&key),url,Instant::now(),"cdp",url.into(),200,"<main><h1>Guide</h1><p>This page has finished rendering with useful content.</p></main>".into(),Some("text/html".into()),None,Vec::new(),Default::default(),escalated).unwrap();
            let sibling =
                SiteCache::key(&url::Url::parse("https://example.org/docs/next").unwrap());
            assert_eq!(
                ctx.site_cache.get(&sibling).map(|e| e.strategy).as_deref(),
                escalated.then_some("cdp")
            );
        }
    }

    #[test]
    fn rendered_landmarks_distinguish_hydrated_pages_from_js_shells() {
        let state = crate::evidence::tests::StateDirectory::new();
        let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
            state_dir: state.path().to_owned(),
            ..Default::default()
        })
        .unwrap();
        let url = "https://example.org/app";
        let key = SiteCache::key(&url::Url::parse(url).unwrap());
        let classify = |html: &str| {
            classify_rendered_result(
                &ctx,
                Some(&key),
                url,
                Instant::now(),
                "cef",
                url.into(),
                200,
                html.into(),
                Some("text/html".into()),
                None,
                Vec::new(),
                Default::default(),
                true,
            )
            .unwrap()
            .content_outcome
        };
        let soft_404 = concat!(
            "<noscript>It is necessary to enable JavaScript</noscript>",
            "<main><h1>Crate not found</h1><p>This crate does not exist on crates.io.</p></main>",
        );
        assert_eq!(classify(soft_404), ContentOutcome::Complete);
        assert_eq!(ctx.site_cache.get(&key).unwrap().strategy, "cef");
        for tag in ["noscript", "script", "template"] {
            let html = format!("<main><{tag}>Please enable JavaScript to continue</{tag}><h1>Item not found</h1><p>The requested package is unavailable.</p></main><script></script><script></script><script></script>");
            assert_eq!(classify(&html), ContentOutcome::Complete);
        }
        for shell in [
            "<div id='root'></div><noscript>Please enable JavaScript</noscript>",
            "<main>Please enable JavaScript to continue</main>",
            "<main><nav>Search Help Contact About Legal and Privacy</nav></main><noscript>Please enable JavaScript to continue</noscript>",
            "<div hidden><main>The requested package is unavailable.</main></div><noscript>Please enable JavaScript to continue</noscript>",
        ] {
            assert_eq!(classify(shell), ContentOutcome::IncompleteShell);
        }
    }

    #[test]
    fn github_blob_data_uses_structured_projection_and_preserves_raw_bytes() {
        let project = |ext: &str, body: &str, options: &extract::ExtractOptions| {
            let url = url::Url::parse(&format!("https://github.com/org/repo/blob/main/file.{ext}"))
                .unwrap();
            let candidate = crate::policy::resolve_raw_source_candidate(&url).unwrap();
            let raw = raw_representation(
                url.as_str(),
                &url,
                &candidate,
                body.as_bytes().to_vec(),
                candidate.raw_url.to_string(),
                200,
                Some("text/plain; charset=utf-8".into()),
                sha256_hex(body.as_bytes()),
                Default::default(),
                false,
            );
            assert_eq!(raw.raw_bytes, body.as_bytes());
            raw_forge_draft(
                &raw.raw_bytes,
                &raw.recipe,
                raw.content_type.as_deref(),
                options,
            )
            .unwrap()
            .finalize(options, false, false)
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
        use crate::policy::classify::classify_definitive_challenge_headers;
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
}
