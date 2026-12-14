use std::time::Instant;

use super::ensure_public_only_url;
use crate::context::RuntimeContext;
use crate::fetch::{acquired_digest, parse_http_url, AcquiredPage, ContentOutcome, FetchError};
use crate::policy::page_cache::{now_unix_secs, CachedPageEntry, Refresh304Outcome};
use crate::policy::RenderMode;
use crate::transport::HttpCacheEvidence;

pub(super) fn page_cache_url_allowed(ctx: &RuntimeContext, target: &url::Url) -> bool {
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

pub(super) fn page_cache_phase_a_eligible(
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
        || ctx.config.proxy.is_active()
        || !page_cache_url_allowed(ctx, parsed)
    {
        return Ok(false);
    }
    Ok(ctx
        .web_bot_auth_signer_for_url(parsed)
        .map_err(FetchError::Transport)?
        .is_none())
}

pub(super) async fn check_cached_robots(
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

pub(super) fn cached_entry_to_acquired_page(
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

pub(super) fn evict_stale(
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

pub(super) fn revalidate_cached_page(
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
