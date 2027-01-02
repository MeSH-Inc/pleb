use std::time::Instant;

use super::{ensure_public_only_url, AcquireRequest};
use crate::calendar::now_unix_secs;
use crate::fetch::{
    final_url_for, parse_http_url, sha256_hex, verify_acquired_digest, AcquiredPage,
    ContentOutcome, FetchError,
};
use crate::http_evidence::{HttpCacheEvidence, PublicCaptureRefusal};
use crate::policy::page_cache::{
    cache_urls_safe, AcceptClass, CacheCommit, CacheObservation, CacheWriteDisposition,
    CachedPageEntry, PageCacheKey, Refresh304Outcome,
};
use crate::policy::{RenderMode, SourceMode};
use crate::runtime::{Acquisition, RuntimeContext};
use crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES;

/// Compact derived per-attempt cache/digest context paired with `&AcquireRequest`
/// so cache and digest-buffer helpers never duplicate `AcquireRequest` fields.
pub(super) struct CacheLookupContext<'a> {
    pub(super) accept_class: AcceptClass,
    pub(super) effective_selector: Option<&'a str>,
    pub(super) html_key: String,
    pub(super) cache_eligible: bool,
    pub(super) cache_key: Option<String>,
    pub(super) max_bytes: usize,
    pub(super) pdf_max_body_bytes: Option<usize>,
}

impl<'a> CacheLookupContext<'a> {
    pub(super) async fn derive(
        ctx: &'a dyn Acquisition,
        req: &AcquireRequest<'a>,
    ) -> std::result::Result<Self, FetchError> {
        let evidence_capture = req.mode.is_public_capture();
        let effective_selector = req.wait_for_selector.or_else(|| {
            req.parsed
                .host_str()
                .and_then(|host| ctx.anonymous().and_then(|a| a.rules.get(host)))
                .and_then(|r| r.wait_for_selector.as_deref())
        });
        let accept_class = effective_accept_class(ctx, req.parsed, req.source_mode);
        let cache_eligible = !evidence_capture
            && page_cache_phase_a_eligible(ctx, req.parsed, req.render_mode, req.no_cache).await?;
        let html_key = PageCacheKey::build(req.parsed, AcceptClass::Html).key_hex();
        let cache_key = cache_eligible.then(|| {
            if matches!(accept_class, AcceptClass::MarkdownNegotiate) {
                PageCacheKey::build(req.parsed, AcceptClass::MarkdownNegotiate).key_hex()
            } else {
                html_key.clone()
            }
        });
        let max_bytes = ctx
            .max_response_bytes()
            .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
        let max_bytes = if evidence_capture {
            max_bytes.min(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES)
        } else {
            max_bytes
        };
        let pdf_max_body_bytes = Some(
            ctx.max_response_bytes()
                .map(|limit| limit.min(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES))
                .unwrap_or(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES),
        );
        Ok(Self {
            accept_class,
            effective_selector,
            html_key,
            cache_eligible,
            cache_key,
            max_bytes,
            pdf_max_body_bytes,
        })
    }

    pub(super) fn accept_markdown(&self) -> bool {
        matches!(self.accept_class, AcceptClass::MarkdownNegotiate)
    }
}

pub(super) struct CachedUrlChain<'a> {
    pub(super) request_url: &'a str,
    pub(super) final_url: &'a str,
    pub(super) extract_base_url: Option<&'a str>,
    pub(super) redirect_urls: &'a [String],
}

pub(super) fn page_cache_url_allowed(ctx: &dyn Acquisition, target: &url::Url) -> bool {
    let Some(ctx) = ctx.anonymous() else {
        return false;
    };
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
    crate::fetch::PublicUrl::parse(ctx, target.as_str(), "url").is_ok()
}

pub(super) async fn page_cache_phase_a_eligible(
    ctx: &dyn Acquisition,
    parsed: &url::Url,
    render_mode: RenderMode,
    no_cache: bool,
) -> std::result::Result<bool, FetchError> {
    if ctx.is_authenticated()
        || no_cache
        || !matches!(render_mode, RenderMode::Auto | RenderMode::Cronet)
        || ctx.proxy().is_active()
        || !page_cache_url_allowed(ctx, parsed)
    {
        return Ok(false);
    }
    Ok(ctx
        .resolve_web_bot_auth_signer_for_url(parsed)
        .await
        .map_err(FetchError::Transport)?
        .is_none())
}

pub(super) async fn check_cached_robots(
    ctx: &dyn Acquisition,
    entry: &crate::policy::page_cache::CachedPageEntry,
    fallback_host: &str,
    respect_robots: bool,
    public_only: bool,
    fresh_since: Option<Instant>,
) -> std::result::Result<(), FetchError> {
    check_cached_robots_urls(
        ctx,
        &CachedUrlChain {
            request_url: &entry.request_url,
            final_url: &entry.final_url,
            extract_base_url: entry.extract_base_url.as_deref(),
            redirect_urls: &entry.redirect_urls,
        },
        fallback_host,
        respect_robots,
        public_only,
        fresh_since,
    )
    .await
}

pub(super) async fn check_cached_robots_urls(
    ctx: &dyn Acquisition,
    chain: &CachedUrlChain<'_>,
    fallback_host: &str,
    respect_robots: bool,
    public_only: bool,
    fresh_since: Option<Instant>,
) -> std::result::Result<(), FetchError> {
    if public_only {
        for candidate in [
            Some(chain.request_url),
            Some(chain.final_url),
            chain.extract_base_url,
        ]
        .into_iter()
        .flatten()
        .chain(chain.redirect_urls.iter().map(String::as_str))
        {
            ensure_public_only_url(&parse_http_url(candidate)?)?;
        }
    }
    if !respect_robots {
        return Ok(());
    }
    let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
    for candidate in std::iter::once(chain.request_url)
        .chain(chain.redirect_urls.iter().map(String::as_str))
        .chain(std::iter::once(chain.final_url))
        .chain(chain.extract_base_url)
    {
        super::enforce_robots(
            ctx,
            &robots_client,
            candidate,
            fallback_host,
            public_only,
            fresh_since,
        )
        .await?;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct CacheRevalidationState {
    pub(super) cache_gen: Option<u64>,
    pub(super) observed_revision: Option<u64>,
    pub(super) stale_evict_revision: Option<u64>,
    pub(super) stale_entry: Option<CachedPageEntry>,
}

impl CacheRevalidationState {
    pub(super) fn observe(&mut self, generation: u64, revision: Option<u64>) {
        self.cache_gen = Some(generation);
        self.observed_revision = revision;
    }

    pub(super) fn observation(&self, key: &str) -> Option<CacheObservation> {
        Some(CacheObservation::new(
            self.cache_gen?,
            key.to_string(),
            self.observed_revision,
        ))
    }

    pub(super) fn evict_observation(&self, key: &str) -> Option<CacheObservation> {
        Some(CacheObservation::new(
            self.cache_gen?,
            key.to_string(),
            Some(self.stale_evict_revision?),
        ))
    }

    pub(super) async fn evict_stale(&self, ctx: &dyn Acquisition, key: Option<&str>) {
        if let Some(obs) = key.and_then(|k| self.evict_observation(k)) {
            evict_cache_observation(ctx, obs).await;
        }
    }
}

pub(super) async fn evict_cache_observation(ctx: &dyn Acquisition, observation: CacheObservation) {
    if observation.revision.is_some() {
        ctx.commit_page(CacheCommit {
            observation,
            disposition: CacheWriteDisposition::EvictOnly,
        })
        .await;
    }
}

pub(super) fn replay_cache_evidence(
    verified_public_egress: bool,
    transport_used_cookies: bool,
    redirect_urls: Vec<String>,
) -> HttpCacheEvidence {
    HttpCacheEvidence {
        verified_public_egress,
        transport_used_cookies,
        redirect_urls,
        ..Default::default()
    }
}

pub(super) fn ensure_entry_within_limit(
    lookup_ctx: &CacheLookupContext<'_>,
    content_type: Option<&str>,
    final_url: &str,
    body_len: usize,
) -> std::result::Result<(), FetchError> {
    let entry_limit = crate::transport::effective_response_body_limit(
        crate::transport::BodySizeLimits {
            base: lookup_ctx.max_bytes,
            pdf: lookup_ctx.pdf_max_body_bytes,
        },
        content_type,
        final_url,
    );
    if body_len > entry_limit {
        return Err(FetchError::ResponseTooLarge {
            url: final_url.to_string(),
            limit_bytes: entry_limit,
        });
    }
    Ok(())
}

pub(super) enum RevalidationTransition {
    NotApplicable,
    Refreshed {
        entry: Box<CachedPageEntry>,
        digest: String,
    },
    RetryUnconditional {
        skip_cache_admit: bool,
    },
    FollowRedirect,
}

pub(super) struct RevalidationCheck<'a> {
    pub(super) cache_key: Option<&'a str>,
    pub(super) status: u16,
    pub(super) final_url: &'a str,
    pub(super) expected_req_url: &'a str,
    pub(super) evidence: &'a HttpCacheEvidence,
    pub(super) expected_sha256: Option<&'a str>,
    pub(super) invalidate_markdown_discovery: bool,
}

pub(super) async fn evaluate_revalidation_transition(
    ctx: &dyn Acquisition,
    cache_state: &mut CacheRevalidationState,
    check: RevalidationCheck<'_>,
) -> std::result::Result<RevalidationTransition, FetchError> {
    if matches!(check.status, 301 | 302 | 303 | 307 | 308) {
        return Ok(RevalidationTransition::FollowRedirect);
    }
    if check.status != 304 {
        return Ok(RevalidationTransition::NotApplicable);
    }
    if check.final_url == check.expected_req_url {
        if let (Some(mut stale), Some(key_hex), Some(gen)) = (
            cache_state.stale_entry.take(),
            check.cache_key,
            cache_state.cache_gen,
        ) {
            if check.invalidate_markdown_discovery {
                // Separate validation of retained HTML bytes from newly advertised
                // representation metadata so a failed mirror fetch never leaves
                // the refreshed HTML entry marked as negatively discovered.
                stale.markdown_discovery_checked = false;
            }
            if let Some((refreshed, digest)) = revalidate_cached_page(
                ctx,
                gen,
                key_hex,
                stale,
                check.evidence,
                check.expected_sha256,
            )
            .await?
            {
                return Ok(RevalidationTransition::Refreshed {
                    entry: Box::new(refreshed),
                    digest,
                });
            }
        }
    }
    Ok(RevalidationTransition::RetryUnconditional {
        skip_cache_admit: true,
    })
}

fn parse_extract_base(raw: Option<&str>) -> Option<url::Url> {
    raw.and_then(|s| url::Url::parse(s).ok())
}

fn parse_cached_links(
    links: Option<crate::policy::page_cache::CachedNavigationLinks>,
) -> crate::fetch::NavigationLinks {
    links
        .unwrap_or_default()
        .into_iter()
        .filter_map(|link| Some((url::Url::parse(&link.0).ok()?, link.1, link.2)))
        .collect()
}

/// Entries are shared by all fragments of an address. Give `entry` the addresses it would have
/// if `requested` had stored it.
pub(super) fn address_entry_as(entry: &mut CachedPageEntry, requested: &url::Url) {
    entry.final_url = final_url_for(&entry.final_url, &entry.request_url, requested.as_str());
    if entry.extract_base_url.as_ref() == Some(&entry.request_url) {
        entry.extract_base_url = Some(requested.to_string());
    }
    entry.request_url = requested.to_string();
}

pub(super) fn cached_entry_to_acquired_page(
    entry: CachedPageEntry,
    acquired_sha256: Option<String>,
    revalidated: bool,
) -> AcquiredPage {
    AcquiredPage {
        acquired_sha256,
        extract_base_url: parse_extract_base(entry.extract_base_url.as_deref()),
        cached: true,
        mirror_metadata: entry.mirror_metadata,
        navigational_links: parse_cached_links(entry.navigational_links),
        acquisition_source: if revalidated {
            crate::history::AcquisitionSource::Revalidated
        } else {
            crate::history::AcquisitionSource::PageCache
        },
        ..AcquiredPage::new(
            entry.body,
            entry.final_url,
            entry.status_code,
            entry.content_type,
            entry.strategy,
            Some(replay_cache_evidence(
                entry.verified_public_egress,
                false,
                entry.redirect_urls,
            )),
        )
    }
}

pub(super) fn cache_navigation(
    navigational_links: &crate::fetch::NavigationLinks,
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
pub(super) fn html_covers_markdown(
    html: &HttpCacheEvidence,
    markdown: &HttpCacheEvidence,
    now: u64,
) -> bool {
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

pub(super) fn can_admit_final_urls(
    ctx: &dyn Acquisition,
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

pub(super) async fn revalidate_cached_page(
    ctx: &dyn Acquisition,
    generation: u64,
    key: &str,
    stale: CachedPageEntry,
    evidence: &HttpCacheEvidence,
    expected_sha256: Option<&str>,
) -> Result<Option<(CachedPageEntry, String)>, FetchError> {
    let Some(ctx) = ctx.anonymous() else {
        return Ok(None);
    };
    let digest = verify_acquired_digest(stale.body_sha256.clone(), expected_sha256);
    match ctx
        .page_cache
        .refresh_on_304_with_admission_async(
            generation,
            key.to_string(),
            stale,
            evidence.clone(),
            now_unix_secs(),
            digest.is_ok(),
        )
        .await
    {
        Ok(Refresh304Outcome::Refreshed(entry)) => digest.map(|digest| Some((*entry, digest))),
        Ok(Refresh304Outcome::AdmissionDeclined) => {
            digest.map(|_| unreachable!("refresh declined after a successful digest check"))
        }
        Ok(Refresh304Outcome::Unusable) | Err(_) => Ok(None),
    }
}

pub(super) fn effective_accept_class(
    ctx: &dyn Acquisition,
    parsed: &url::Url,
    source_mode: SourceMode,
) -> AcceptClass {
    let rule = parsed
        .host_str()
        .and_then(|host| ctx.anonymous().and_then(|a| a.rules.get(host)));
    let accept_markdown = source_mode == SourceMode::Negotiate
        || (source_mode == SourceMode::Auto && rule.is_some_and(|r| r.accept_markdown));
    if accept_markdown {
        AcceptClass::MarkdownNegotiate
    } else {
        AcceptClass::Html
    }
}

fn digest_buffer_request_url(parsed: &url::Url) -> String {
    let mut normalized = parsed.clone();
    normalized.set_fragment(None);
    normalized.into()
}

fn digest_buffer_class_key(
    accept: AcceptClass,
    reveal: crate::extract::RevealPolicy,
    scroll_steps: usize,
    wait_for_selector: Option<&str>,
) -> String {
    let accept = match accept {
        AcceptClass::Html => "html",
        AcceptClass::MarkdownNegotiate => "markdown_negotiate",
        AcceptClass::Raw => "raw",
    };
    format!(
        "accept={accept}|reveal={reveal:?}|scroll={scroll_steps}|wait={}",
        wait_for_selector.unwrap_or("")
    )
}

async fn session_buffer_eligible(
    ctx: &RuntimeContext,
    req: &AcquireRequest<'_>,
) -> std::result::Result<bool, FetchError> {
    let evidence_capture = req.mode.is_public_capture();
    let static_probe = matches!(req.mode, super::AcquisitionMode::StaticReveal);
    if evidence_capture
        || static_probe
        || req.no_cache
        || req.override_client.is_some()
        || ctx.config.proxy.is_env()
        || !req.parsed.username().is_empty()
        || req.parsed.password().is_some()
        || crate::policy::page_cache::credential_query(req.parsed)
    {
        return Ok(false);
    }
    Ok(ctx
        .resolve_web_bot_auth_signer_for_url(req.parsed)
        .await
        .map_err(FetchError::Transport)?
        .is_none())
}

fn digest_buffer_meta_compatible(
    meta: &crate::daemon::protocol::DigestBufferMetadata,
    render_mode: RenderMode,
    source_mode: SourceMode,
    collect_links: bool,
    public_only: bool,
    respect_robots: bool,
    allow_session_cef: bool,
) -> bool {
    let is_session_cef = allow_session_cef && meta.strategy == "cef";
    let render_ok = match render_mode {
        RenderMode::Auto => {
            !matches!(meta.strategy.as_str(), "cef" | "cdp" | "cdp_attach") || is_session_cef
        }
        RenderMode::Cronet => !matches!(meta.strategy.as_str(), "cef" | "cdp" | "cdp_attach"),
        RenderMode::Cef => is_session_cef,
        RenderMode::Cdp => false,
    };
    if !render_ok {
        return false;
    }
    if source_mode == SourceMode::Literal
        && matches!(
            meta.strategy.as_str(),
            "markdown_mirror" | "markdown_negotiated" | "structured_api" | "feed_rewrite"
        )
    {
        return false;
    }
    if source_mode != SourceMode::Literal
        && !meta.markdown_discovery_checked
        && !matches!(
            meta.strategy.as_str(),
            "markdown_mirror"
                | "markdown_negotiated"
                | "structured_api"
                | "feed_rewrite"
                | "pdf"
                | "cef"
        )
    {
        return false;
    }
    if collect_links && matches!(meta.strategy.as_str(), "structured_api" | "feed_rewrite") {
        return false;
    }
    if collect_links
        && (meta.strategy == "markdown_mirror" || meta.mirror_metadata.is_some())
        && meta.navigational_links.is_none()
    {
        return false;
    }
    if public_only && !meta.verified_public_egress {
        return false;
    }
    if respect_robots
        && (meta.had_redirects || meta.request_url != meta.final_url)
        && meta.redirect_urls.is_empty()
    {
        return false;
    }
    cache_urls_safe(
        &meta.request_url,
        &meta.final_url,
        meta.extract_base_url.as_deref(),
        &meta.redirect_urls,
    )
}

pub(super) async fn try_daemon_digest_lookup(
    ctx: &dyn Acquisition,
    req: &AcquireRequest<'_>,
    lookup_ctx: &CacheLookupContext<'_>,
    host: &str,
    fresh_since: Option<Instant>,
) -> std::result::Result<Option<AcquiredPage>, FetchError> {
    let static_probe = matches!(req.mode, super::AcquisitionMode::StaticReveal);
    let Some(expected) = req.expected_sha256.filter(|_| !static_probe) else {
        return Ok(None);
    };
    if req.render_mode == RenderMode::Cdp {
        return Ok(None);
    }
    let Some(ctx) = ctx.anonymous() else {
        return Ok(None);
    };
    if !session_buffer_eligible(ctx, req).await? {
        return Ok(None);
    }
    let proxy_key = crate::daemon::protocol::storage_key(ctx.config.proxy.explicit_url());
    let req_url = digest_buffer_request_url(req.parsed);
    let class_key = digest_buffer_class_key(
        lookup_ctx.accept_class,
        req.reveal,
        req.scroll_steps,
        lookup_ctx.effective_selector,
    );
    let allow_relaxed_class_key = req.reveal == crate::extract::RevealPolicy::None
        && req.scroll_steps == 0
        && lookup_ctx.effective_selector.is_none();

    let hit = if let Some(entry) = ctx.lookup_session_digest(
        &proxy_key,
        &req_url,
        &class_key,
        expected,
        allow_relaxed_class_key,
        |meta| {
            digest_buffer_meta_compatible(
                meta,
                req.render_mode,
                req.source_mode,
                req.collect_links,
                req.public_only,
                req.respect_robots,
                true,
            )
        },
    ) {
        Some(entry)
    } else if ctx.config.use_daemon && req.render_mode != RenderMode::Cef {
        let rpc_limit = lookup_ctx
            .max_bytes
            .max(lookup_ctx.pdf_max_body_bytes.unwrap_or(0));
        crate::daemon::client::daemon_digest_lookup(
            &ctx.config.state_dir,
            &proxy_key,
            &req_url,
            &class_key,
            expected,
            rpc_limit,
        )
        .await
        .filter(|(_, meta)| {
            digest_buffer_meta_compatible(
                meta,
                req.render_mode,
                req.source_mode,
                req.collect_links,
                req.public_only,
                req.respect_robots,
                false,
            )
        })
    } else {
        None
    };

    let Some((body, meta)) = hit else {
        return Ok(None);
    };
    check_cached_robots_urls(
        ctx,
        &CachedUrlChain {
            request_url: &meta.request_url,
            final_url: &meta.final_url,
            extract_base_url: meta.extract_base_url.as_deref(),
            redirect_urls: &meta.redirect_urls,
        },
        host,
        req.respect_robots,
        req.public_only,
        fresh_since,
    )
    .await?;
    ensure_entry_within_limit(
        lookup_ctx,
        meta.content_type.as_deref(),
        &meta.final_url,
        body.len(),
    )?;
    let replay_evidence = (meta.strategy != "cef").then(|| {
        replay_cache_evidence(
            meta.verified_public_egress,
            meta.transport_used_cookies,
            meta.redirect_urls,
        )
    });
    Ok(Some(AcquiredPage {
        acquired_sha256: Some(expected.to_ascii_lowercase()),
        extract_base_url: parse_extract_base(meta.extract_base_url.as_deref()),
        cached: true,
        capture_meta: meta.capture_meta,
        mirror_metadata: meta.mirror_metadata,
        navigational_links: parse_cached_links(meta.navigational_links),
        acquisition_source: crate::history::AcquisitionSource::Memory,
        ..AcquiredPage::new(
            body,
            final_url_for(&meta.final_url, &meta.request_url, req.parsed.as_str()),
            meta.status_code,
            meta.content_type,
            meta.strategy,
            replay_evidence,
        )
    }))
}

fn digest_buffer_page_evidence_with_limit(
    page: &AcquiredPage,
    max_entry_bytes: usize,
) -> Option<&HttpCacheEvidence> {
    if page.cached
        || page.status_code != 200
        || page.content_outcome != ContentOutcome::Complete
        || matches!(page.strategy.as_str(), "cef" | "cdp" | "cdp_attach")
        || page.body.len() > max_entry_bytes
    {
        return None;
    }
    let ev = page.cache_evidence.as_ref()?;
    if !ev.cache_evidence_complete
        || ev.has_no_store_any_hop()
        || matches!(
            ev.first_refusal,
            Some(
                PublicCaptureRefusal::AuthenticatedRequest
                    | PublicCaptureRefusal::IncompleteHeaders
            )
        )
    {
        return None;
    }
    Some(ev)
}

#[cfg(test)]
fn digest_buffer_page_evidence(page: &AcquiredPage) -> Option<&HttpCacheEvidence> {
    digest_buffer_page_evidence_with_limit(page, crate::daemon::protocol::MAX_DIGEST_ENTRY_BYTES)
}

fn is_daemon_digest_shareable(ev: &HttpCacheEvidence) -> bool {
    !ev.had_set_cookie_any_hop
        && !ev.transport_used_cookies
        && ev.first_refusal != Some(PublicCaptureRefusal::SetCookie)
}

fn session_cef_buffer_eligible<'a>(
    page: &'a AcquiredPage,
    req: &AcquireRequest<'_>,
) -> Option<&'a crate::transport::cef::CefCacheCustody> {
    if page.cached
        || req.public_only
        || page.status_code != 200
        || page.content_outcome != ContentOutcome::Complete
        || page.strategy != "cef"
        || page.body.len() > crate::runtime::MAX_SESSION_DIGEST_ENTRY_BYTES
    {
        return None;
    }
    let custody = page.cef_custody.as_ref()?;
    // SessionDigestBuffer is private to one RuntimeContext (never shared across sessions or disk),
    // matching plain HTTP `digest_buffer_page_evidence_with_limit`, which admits Set-Cookie while
    // keeping `no-store` excluded and keeping Set-Cookie out of shared/disk caches.
    (custody.complete && !custody.has_no_store).then_some(custody)
}

pub(super) async fn in_flight_coalesce_key(
    ctx: &dyn Acquisition,
    req: &AcquireRequest<'_>,
    lookup_ctx: &CacheLookupContext<'_>,
) -> std::result::Result<Option<crate::runtime::InFlightAcquisitionKey>, FetchError> {
    if req.expected_sha256.is_some() || req.render_mode == RenderMode::Cdp {
        return Ok(None);
    }
    let Some(anon) = ctx.anonymous() else {
        return Ok(None);
    };
    if !session_buffer_eligible(anon, req).await? {
        return Ok(None);
    }
    let render_mode = match req.render_mode {
        RenderMode::Auto => 0,
        RenderMode::Cronet => 1,
        RenderMode::Cef => 2,
        RenderMode::Cdp => return Ok(None),
    };
    let source_mode = match req.source_mode {
        SourceMode::Auto => 0,
        SourceMode::Negotiate => 1,
        SourceMode::Literal => 2,
    };
    let accept_class = match lookup_ctx.accept_class {
        AcceptClass::Html => 0,
        AcceptClass::MarkdownNegotiate => 1,
        AcceptClass::Raw => 2,
    };
    let reveal = match req.reveal {
        crate::extract::RevealPolicy::Auto => 0,
        crate::extract::RevealPolicy::None => 1,
        crate::extract::RevealPolicy::Disclosures => 2,
        crate::extract::RevealPolicy::Tabs => 3,
        crate::extract::RevealPolicy::All => 4,
    };
    let scoped_site = match req.mode {
        super::AcquisitionMode::ScopedSearch(site) => site.to_vec(),
        _ => Vec::new(),
    };
    Ok(Some(crate::runtime::InFlightAcquisitionKey {
        proxy_key: crate::daemon::protocol::storage_key(anon.config.proxy.explicit_url()),
        request_url: digest_buffer_request_url(req.parsed),
        render_mode,
        source_mode,
        accept_class,
        public_only: req.public_only,
        respect_robots: req.respect_robots,
        reveal,
        scroll_steps: req.scroll_steps,
        wait_for_selector: lookup_ctx.effective_selector.map(str::to_owned),
        collect_links: req.collect_links,
        max_bytes: lookup_ctx.max_bytes,
        pdf_max_body_bytes: lookup_ctx.pdf_max_body_bytes,
        scoped_site,
    }))
}

pub(super) async fn build_shared_in_flight_page(
    ctx: &dyn Acquisition,
    req: &AcquireRequest<'_>,
    page: &AcquiredPage,
) -> Option<std::sync::Arc<crate::runtime::SharedInFlightPage>> {
    let anon = ctx.anonymous()?;
    let cef_custody = session_cef_buffer_eligible(page, req).filter(|c| !c.has_set_cookie);
    let is_cef = cef_custody.is_some();
    let http_ev = if is_cef {
        None
    } else {
        let ev = digest_buffer_page_evidence_with_limit(
            page,
            crate::runtime::MAX_SESSION_DIGEST_ENTRY_BYTES,
        )?;
        // Unpinned in-flight coalescing must also reject any Set-Cookie or
        // cookie-bearing hop so concurrent requests cannot cross-share
        // cookie-scoped responses.
        if !is_daemon_digest_shareable(ev) {
            return None;
        }
        Some(ev)
    };
    let req_url = req.parsed.to_string();
    let extract_base_url = page.extract_base_url.as_ref().map(|u| u.to_string());
    let (verified_public_egress, redirect_urls) = match (http_ev, cef_custody) {
        (Some(ev), _) => (ev.verified_public_egress, ev.redirect_urls.clone()),
        (None, Some(custody)) => (false, custody.redirect_urls.clone()),
        (None, None) => return None,
    };
    if !cache_urls_safe(
        &req_url,
        &page.final_url,
        extract_base_url.as_deref(),
        &redirect_urls,
    ) {
        return None;
    }
    let final_parsed = url::Url::parse(&page.final_url).ok()?;
    if !matches!(
        anon.resolve_web_bot_auth_signer_for_url(&final_parsed)
            .await,
        Ok(None)
    ) {
        return None;
    }
    let navigational_links =
        (!page.navigational_links.is_empty()).then(|| cache_navigation(&page.navigational_links));
    Some(std::sync::Arc::new(crate::runtime::SharedInFlightPage {
        body: page.body.clone(),
        body_is_utf8: page.body_is_utf8,
        acquired_sha256: page.acquired_sha256.clone(),
        request_url: req_url,
        final_url: page.final_url.clone(),
        extract_base_url,
        status_code: page.status_code,
        content_type: page.content_type.clone(),
        strategy: page.strategy.clone(),
        content_outcome: page.content_outcome,
        escalated: page.escalated,
        warning: page.warning.clone(),
        capture_meta: page.capture_meta.clone(),
        mirror_metadata: page.mirror_metadata.clone(),
        navigational_links,
        navigation_clipped: page.navigation_clipped,
        verified_public_egress,
        redirect_urls,
        is_cef,
    }))
}

pub(super) async fn shared_in_flight_to_acquired_page(
    ctx: &dyn Acquisition,
    req: &AcquireRequest<'_>,
    lookup_ctx: &CacheLookupContext<'_>,
    host: &str,
    shared: &crate::runtime::SharedInFlightPage,
) -> std::result::Result<AcquiredPage, FetchError> {
    check_cached_robots_urls(
        ctx,
        &CachedUrlChain {
            request_url: &shared.request_url,
            final_url: &shared.final_url,
            extract_base_url: shared.extract_base_url.as_deref(),
            redirect_urls: &shared.redirect_urls,
        },
        host,
        req.respect_robots,
        req.public_only,
        None,
    )
    .await?;
    ensure_entry_within_limit(
        lookup_ctx,
        shared.content_type.as_deref(),
        &shared.final_url,
        shared.body.len(),
    )?;
    let replay_evidence = (!shared.is_cef).then(|| {
        replay_cache_evidence(
            shared.verified_public_egress,
            false,
            shared.redirect_urls.clone(),
        )
    });
    Ok(AcquiredPage {
        body_is_utf8: shared.body_is_utf8,
        acquired_sha256: shared.acquired_sha256.clone(),
        extract_base_url: parse_extract_base(shared.extract_base_url.as_deref()),
        content_outcome: shared.content_outcome,
        escalated: shared.escalated,
        cached: true,
        warning: shared.warning.clone(),
        capture_meta: shared.capture_meta.clone(),
        mirror_metadata: shared.mirror_metadata.clone(),
        navigational_links: parse_cached_links(shared.navigational_links.clone()),
        navigation_clipped: shared.navigation_clipped,
        acquisition_source: crate::history::AcquisitionSource::Memory,
        ..AcquiredPage::new(
            shared.body.clone(),
            final_url_for(&shared.final_url, &shared.request_url, req.parsed.as_str()),
            shared.status_code,
            shared.content_type.clone(),
            shared.strategy.clone(),
            replay_evidence,
        )
    })
}

pub(super) async fn maybe_store_daemon_digest(
    ctx: &dyn Acquisition,
    req: &AcquireRequest<'_>,
    lookup_ctx: &CacheLookupContext<'_>,
    page: &mut AcquiredPage,
) {
    let cef_custody = session_cef_buffer_eligible(page, req);
    let is_session_cef = cef_custody.is_some();
    let http_ev = (!is_session_cef)
        .then(|| {
            digest_buffer_page_evidence_with_limit(
                page,
                crate::runtime::MAX_SESSION_DIGEST_ENTRY_BYTES,
            )
        })
        .flatten();
    if !is_session_cef && http_ev.is_none() {
        return;
    }
    let Some(ctx) = ctx.anonymous() else {
        return;
    };
    if !matches!(session_buffer_eligible(ctx, req).await, Ok(true)) {
        return;
    }
    let expected_sha256 = req.expected_sha256;
    let key_url = digest_buffer_request_url(req.parsed);
    // Kept whole, to tell a fragment of the request from one that a redirect named.
    let req_url = req.parsed.to_string();
    let extract_base_str = page.extract_base_url.as_ref().map(|u| u.to_string());
    let (
        redirect_urls,
        verified_public_egress,
        transport_used_cookies,
        markdown_discovery_checked,
        daemon_shareable,
    ) = match (http_ev, cef_custody) {
        (Some(ev), _) => (
            ev.redirect_urls.clone(),
            ev.verified_public_egress,
            ev.transport_used_cookies,
            ev.markdown_discovery_checked,
            is_daemon_digest_shareable(ev),
        ),
        (None, Some(custody)) => (custody.redirect_urls.clone(), false, false, false, false),
        (None, None) => unreachable!("checked above"),
    };
    if !cache_urls_safe(
        &req_url,
        &page.final_url,
        extract_base_str.as_deref(),
        &redirect_urls,
    ) {
        return;
    }
    if let Ok(final_parsed) = url::Url::parse(&page.final_url) {
        if !matches!(
            ctx.resolve_web_bot_auth_signer_for_url(&final_parsed).await,
            Ok(None)
        ) {
            return;
        }
    } else {
        return;
    }
    let digest = page
        .acquired_sha256
        .get_or_insert_with(|| sha256_hex(&page.body))
        .clone();
    if expected_sha256.is_some_and(|exp| !digest.eq_ignore_ascii_case(exp)) {
        return;
    }
    let had_redirects = !redirect_urls.is_empty() || req_url != page.final_url;
    let meta = crate::daemon::protocol::DigestBufferMetadata {
        request_url: req_url,
        final_url: page.final_url.clone(),
        extract_base_url: extract_base_str,
        status_code: page.status_code,
        content_type: page.content_type.clone(),
        strategy: page.strategy.clone(),
        verified_public_egress,
        transport_used_cookies,
        markdown_discovery_checked,
        redirect_urls,
        had_redirects,
        mirror_metadata: page.mirror_metadata.clone(),
        navigational_links: ((page.strategy == "markdown_mirror"
            || page.mirror_metadata.is_some())
            && !page.navigation_clipped)
            .then(|| cache_navigation(&page.navigational_links)),
        capture_meta: page.capture_meta.clone(),
    };
    let proxy_key = crate::daemon::protocol::storage_key(ctx.config.proxy.explicit_url());
    let class_key = digest_buffer_class_key(
        lookup_ctx.accept_class,
        req.reveal,
        req.scroll_steps,
        lookup_ctx.effective_selector,
    );
    ctx.store_session_digest(
        proxy_key.clone(),
        key_url.clone(),
        class_key.clone(),
        &digest,
        &page.body,
        meta.clone(),
    );
    if daemon_shareable
        && ctx.config.use_daemon
        && page.body.len() <= crate::daemon::protocol::MAX_DIGEST_ENTRY_BYTES
    {
        crate::daemon::client::daemon_digest_store(
            &ctx.config.state_dir,
            &proxy_key,
            &key_url,
            &class_key,
            &digest,
            &page.body,
            &meta,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_page(strategy: &str, cache_evidence: Option<HttpCacheEvidence>) -> AcquiredPage {
        AcquiredPage {
            cache_evidence,
            body: b"<html><body><main><p>Content</p></main></body></html>".to_vec(),
            body_is_utf8: strategy == "cef",
            acquired_sha256: None,
            final_url: "https://example.org/doc".into(),
            extract_base_url: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            strategy: strategy.into(),
            content_outcome: ContentOutcome::Complete,
            escalated: false,
            cached: false,
            warning: None,
            parsed: None,
            capture_meta: Default::default(),
            pending_pdf_cache: None,
            mirror_metadata: None,
            navigational_links: Vec::new(),
            navigation_clipped: false,
            acquisition_source: crate::history::AcquisitionSource::Network,
            cef_custody: None,
        }
    }

    #[test]
    fn digest_buffer_excludes_cef_and_missing_or_no_store_cache_evidence() {
        // CEF lacks response Cache-Control evidence and must never enter the digest buffer.
        assert!(digest_buffer_page_evidence(&sample_page("cef", None)).is_none());
        let valid_ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["private, max-age=60".into()],
            ..Default::default()
        };
        assert!(digest_buffer_page_evidence(&sample_page("cef", Some(valid_ev.clone()))).is_none());

        // Any strategy without affirmative cache_evidence is refused.
        assert!(digest_buffer_page_evidence(&sample_page("cronet", None)).is_none());

        // Incomplete header evidence or no-store is refused.
        let incomplete_ev = HttpCacheEvidence {
            cache_evidence_complete: false,
            ..Default::default()
        };
        assert!(digest_buffer_page_evidence(&sample_page("cronet", Some(incomplete_ev))).is_none());
        let nostore_ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["private, no-store".into()],
            ..Default::default()
        };
        assert!(digest_buffer_page_evidence(&sample_page("cronet", Some(nostore_ev))).is_none());

        // Complete non-no-store network evidence is admissible.
        assert!(digest_buffer_page_evidence(&sample_page("cronet", Some(valid_ev))).is_some());

        // For the cross-process daemon path (allow_session_cef = false), CEF metadata is rejected for all modes.
        let cef_meta = crate::daemon::protocol::DigestBufferMetadata {
            request_url: "https://example.org/doc".into(),
            final_url: "https://example.org/doc".into(),
            extract_base_url: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            strategy: "cef".into(),
            verified_public_egress: false,
            transport_used_cookies: false,
            markdown_discovery_checked: false,
            redirect_urls: Vec::new(),
            had_redirects: false,
            mirror_metadata: None,
            navigational_links: None,
            capture_meta: Default::default(),
        };
        for mode in [
            RenderMode::Auto,
            RenderMode::Cronet,
            RenderMode::Cef,
            RenderMode::Cdp,
        ] {
            assert!(
                !digest_buffer_meta_compatible(
                    &cef_meta,
                    mode,
                    SourceMode::Auto,
                    false,
                    false,
                    true,
                    false,
                ),
                "daemon CEF digest entry must not be compatible with {mode:?}"
            );
        }
        // In-process session CEF (allow_session_cef = true) admits pinned Auto/Cef non-public-only reads,
        // while still rejecting Cronet, Cdp, and public_only.
        assert!(digest_buffer_meta_compatible(
            &cef_meta,
            RenderMode::Auto,
            SourceMode::Auto,
            false,
            false,
            true,
            true,
        ));
        assert!(digest_buffer_meta_compatible(
            &cef_meta,
            RenderMode::Cef,
            SourceMode::Auto,
            false,
            false,
            true,
            true,
        ));
        assert!(!digest_buffer_meta_compatible(
            &cef_meta,
            RenderMode::Cronet,
            SourceMode::Auto,
            false,
            false,
            true,
            true,
        ));
        assert!(!digest_buffer_meta_compatible(
            &cef_meta,
            RenderMode::Cdp,
            SourceMode::Auto,
            false,
            false,
            true,
            true,
        ));
        assert!(!digest_buffer_meta_compatible(
            &cef_meta,
            RenderMode::Auto,
            SourceMode::Auto,
            false,
            true,
            true,
            true,
        ));
    }

    #[test]
    fn combined_no_store_under_set_cookie_is_refused_by_digest_buffer() {
        let mut html_ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        html_ev.capture_header("Set-Cookie", "sid=1");
        html_ev.capture_header("Cache-Control", "no-store");

        let mut mirror_ev = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        mirror_ev.capture_header("Cache-Control", "private");

        mirror_ev.merge_hop(&html_ev);
        assert_eq!(
            mirror_ev.first_refusal,
            Some(PublicCaptureRefusal::SetCookie)
        );
        assert!(mirror_ev.any_no_store);
        assert!(
            digest_buffer_page_evidence(&sample_page("markdown_mirror", Some(mirror_ev))).is_none(),
            "no-store concealed under Set-Cookie on HTML hop must refuse digest buffering"
        );

        // Inverse: Set-Cookie alone without no-store combined with private mirror remains admissible.
        let mut cookie_only_html = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        cookie_only_html.capture_header("Set-Cookie", "sid=1");
        let mut private_mirror = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        private_mirror.capture_header("Cache-Control", "private");
        private_mirror.merge_hop(&cookie_only_html);
        assert_eq!(
            private_mirror.first_refusal,
            Some(PublicCaptureRefusal::SetCookie)
        );
        assert!(!private_mirror.any_no_store);
        assert!(
            digest_buffer_page_evidence(&sample_page("markdown_mirror", Some(private_mirror.clone())))
                .is_some(),
            "Set-Cookie + private without no-store should remain eligible for private session digest buffer"
        );
        assert!(
            !is_daemon_digest_shareable(&private_mirror),
            "any-hop Set-Cookie must never be promoted to shared daemon digest buffer"
        );
    }

    #[test]
    fn digest_buffer_class_key_distinguishes_accept_classes() {
        let html_key = digest_buffer_class_key(
            AcceptClass::Html,
            crate::extract::RevealPolicy::None,
            0,
            None,
        );
        let md_key = digest_buffer_class_key(
            AcceptClass::MarkdownNegotiate,
            crate::extract::RevealPolicy::None,
            0,
            None,
        );
        assert_ne!(html_key, md_key);
    }

    #[tokio::test]
    async fn live_markdown_mirror_refuses_digest_buffer_when_html_had_no_store_and_set_cookie() {
        use crate::fetch::acquire::{acquire_page, AcquisitionMode};
        use crate::fs_private::ensure_private_dir;
        use crate::runtime::RuntimeConfig;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(9100);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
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
                    let (extra_hdr, ct, body) = match path {
                        "/doc" => (
                            "Cache-Control: no-store\r\nSet-Cookie: sid=1\r\nLink: </doc.md>; rel=\"alternate\"; type=\"text/markdown\"\r\n",
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Doc</h1><p>Private doc.</p></main></body></html>",
                        ),
                        "/doc.md" => (
                            "Cache-Control: private\r\n",
                            "text/markdown; charset=utf-8",
                            "# Doc\n\nPrivate markdown mirror.\n",
                        ),
                        _ => ("", "text/plain", "not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\n{extra_hdr}Content-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            allow_local_page_cache_for_tests: true,
            ..Default::default()
        })
        .unwrap();

        let parsed = url::Url::parse(&format!("http://{addr}/doc")).unwrap();
        let page = acquire_page(
            &ctx,
            super::super::AcquireRequest {
                override_client: None,
                parsed: &parsed,
                render_mode: RenderMode::Cronet,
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
            },
            None,
        )
        .await
        .unwrap();

        assert_eq!(page.strategy, "markdown_mirror");
        let ev = page
            .cache_evidence
            .as_ref()
            .expect("network acquisition carries cache_evidence");
        assert_eq!(ev.first_refusal, Some(PublicCaptureRefusal::SetCookie));
        assert!(ev.any_no_store);
        assert!(
            digest_buffer_page_evidence(&page).is_none(),
            "combined HTML no-store + Set-Cookie + private /doc.md must be refused"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn digest_buffer_metadata_roundtrips_cookie_and_redirect_custody_without_assuming_public() {
        let json = r#"{
            "request_url": "https://example.org/start",
            "final_url": "https://example.org/final",
            "status_code": 200,
            "strategy": "cronet",
            "redirect_urls": ["https://example.org/mid"],
            "had_redirects": true,
            "transport_used_cookies": true
        }"#;
        let meta: crate::daemon::protocol::DigestBufferMetadata =
            serde_json::from_str(json).unwrap();
        assert!(
            !meta.verified_public_egress,
            "missing verified_public_egress must default to false"
        );
        assert!(meta.transport_used_cookies);
        assert_eq!(meta.redirect_urls, vec!["https://example.org/mid"]);
        assert!(digest_buffer_meta_compatible(
            &meta,
            RenderMode::Auto,
            SourceMode::Literal,
            false,
            false,
            true,
            false,
        ));
        assert!(
            !digest_buffer_meta_compatible(
                &meta,
                RenderMode::Auto,
                SourceMode::Literal,
                false,
                true,
                true,
                false,
            ),
            "public-only replay must reject entry without verified_public_egress"
        );
    }
}
