use std::time::Instant;

use super::ensure_public_only_url;
use crate::context::RuntimeContext;
use crate::fetch::{
    acquired_digest, parse_http_url, sha256_hex, AcquiredPage, ContentOutcome, FetchError,
};
use crate::policy::page_cache::{
    cache_control_forbids_digest_buffer, cache_urls_safe, now_unix_secs, AcceptClass,
    CachedPageEntry, PublicCaptureRefusal, Refresh304Outcome,
};
use crate::policy::{RenderMode, SourceMode};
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
    check_cached_robots_urls(
        ctx,
        &entry.request_url,
        &entry.final_url,
        entry.extract_base_url.as_deref(),
        &entry.redirect_urls,
        fallback_host,
        respect_robots,
        public_only,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn check_cached_robots_urls(
    ctx: &RuntimeContext,
    request_url: &str,
    final_url: &str,
    extract_base_url: Option<&str>,
    redirect_urls: &[String],
    fallback_host: &str,
    respect_robots: bool,
    public_only: bool,
) -> std::result::Result<(), FetchError> {
    if public_only {
        for candidate in [Some(request_url), Some(final_url), extract_base_url]
            .into_iter()
            .flatten()
            .chain(redirect_urls.iter().map(String::as_str))
        {
            ensure_public_only_url(&parse_http_url(candidate)?)?;
        }
    }
    if !respect_robots {
        return Ok(());
    }
    let fresh_since = Some(Instant::now());
    let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
    for candidate in std::iter::once(request_url)
        .chain(redirect_urls.iter().map(String::as_str))
        .chain(std::iter::once(final_url))
        .chain(extract_base_url)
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
        body_is_utf8: false,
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

pub(super) fn effective_accept_class(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    source_mode: SourceMode,
) -> AcceptClass {
    let rule = parsed.host_str().and_then(|host| ctx.rules.get(host));
    let accept_markdown = source_mode == SourceMode::Negotiate
        || (source_mode == SourceMode::Auto && rule.is_some_and(|r| r.accept_markdown));
    if accept_markdown {
        AcceptClass::MarkdownNegotiate
    } else {
        AcceptClass::Html
    }
}

#[cfg(unix)]
fn digest_buffer_request_url(parsed: &url::Url) -> String {
    let mut normalized = parsed.clone();
    normalized.set_fragment(None);
    normalized.into()
}

#[cfg(unix)]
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

#[cfg(unix)]
fn digest_buffer_eligible(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    no_cache: bool,
    capture_axtree: bool,
    evidence_capture: bool,
    static_probe: bool,
    has_override_client: bool,
) -> std::result::Result<bool, FetchError> {
    if evidence_capture
        || static_probe
        || no_cache
        || capture_axtree
        || has_override_client
        || !ctx.config.use_daemon
        || ctx.config.proxy.is_env()
        || ctx.is_authenticated()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || crate::policy::page_cache::credential_query(parsed)
    {
        return Ok(false);
    }
    Ok(ctx
        .web_bot_auth_signer_for_url(parsed)
        .map_err(FetchError::Transport)?
        .is_none())
}

#[cfg(unix)]
fn digest_buffer_meta_compatible(
    meta: &crate::daemon::protocol::DigestBufferMetadata,
    render_mode: RenderMode,
    source_mode: SourceMode,
    collect_links: bool,
    public_only: bool,
    respect_robots: bool,
) -> bool {
    let render_ok = match render_mode {
        RenderMode::Auto | RenderMode::Cronet => !matches!(meta.strategy.as_str(), "cef" | "cdp"),
        RenderMode::Cef | RenderMode::Cdp => false,
    };
    if !render_ok {
        return false;
    }
    if source_mode == SourceMode::Literal
        && matches!(
            meta.strategy.as_str(),
            "markdown_mirror" | "markdown_negotiated"
        )
    {
        return false;
    }
    if source_mode != SourceMode::Literal
        && !meta.markdown_discovery_checked
        && !matches!(
            meta.strategy.as_str(),
            "markdown_mirror" | "markdown_negotiated" | "pdf"
        )
    {
        return false;
    }
    if meta.strategy == "markdown_mirror"
        && (source_mode == SourceMode::Literal
            || (collect_links && meta.navigational_links.is_none()))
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

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn try_daemon_digest_lookup(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    host: &str,
    render_mode: RenderMode,
    source_mode: SourceMode,
    accept_class: AcceptClass,
    wait_for_selector: Option<&str>,
    reveal: crate::extract::RevealPolicy,
    scroll_steps: usize,
    respect_robots: bool,
    capture_axtree: bool,
    no_cache: bool,
    public_only: bool,
    collect_links: bool,
    evidence_capture: bool,
    static_probe: bool,
    has_override_client: bool,
    expected_sha256: Option<&str>,
    max_bytes: usize,
    pdf_max_body_bytes: Option<usize>,
) -> std::result::Result<Option<AcquiredPage>, FetchError> {
    let Some(expected) = expected_sha256 else {
        return Ok(None);
    };
    if matches!(render_mode, RenderMode::Cef | RenderMode::Cdp) {
        return Ok(None);
    }
    if !digest_buffer_eligible(
        ctx,
        parsed,
        no_cache,
        capture_axtree,
        evidence_capture,
        static_probe,
        has_override_client,
    )? {
        return Ok(None);
    }
    let proxy_key = crate::daemon::protocol::storage_key(ctx.config.proxy.explicit_url());
    let req_url = digest_buffer_request_url(parsed);
    let class_key = digest_buffer_class_key(accept_class, reveal, scroll_steps, wait_for_selector);
    let rpc_limit = max_bytes.max(pdf_max_body_bytes.unwrap_or(0));
    let Some((body, meta)) = crate::daemon::client::daemon_digest_lookup(
        &ctx.config.state_dir,
        &proxy_key,
        &req_url,
        &class_key,
        expected,
        rpc_limit,
    )
    .await
    else {
        return Ok(None);
    };
    if !digest_buffer_meta_compatible(
        &meta,
        render_mode,
        source_mode,
        collect_links,
        public_only,
        respect_robots,
    ) {
        return Ok(None);
    }
    check_cached_robots_urls(
        ctx,
        &meta.request_url,
        &meta.final_url,
        meta.extract_base_url.as_deref(),
        &meta.redirect_urls,
        host,
        respect_robots,
        public_only,
    )
    .await?;
    let entry_limit = crate::transport::effective_response_body_limit(
        crate::transport::BodySizeLimits {
            base: max_bytes,
            pdf: pdf_max_body_bytes,
        },
        meta.content_type.as_deref(),
        &meta.final_url,
    );
    if body.len() > entry_limit {
        return Err(FetchError::ResponseTooLarge {
            url: meta.final_url,
            limit_bytes: entry_limit,
        });
    }
    let extract_base_url = meta
        .extract_base_url
        .as_deref()
        .and_then(|s| url::Url::parse(s).ok());
    Ok(Some(AcquiredPage {
        cache_evidence: None,
        body,
        body_is_utf8: false,
        acquired_sha256: Some(expected.to_ascii_lowercase()),
        final_url: meta.final_url,
        extract_base_url,
        status_code: meta.status_code,
        content_type: meta.content_type,
        strategy: meta.strategy,
        content_outcome: ContentOutcome::Complete,
        escalated: false,
        cached: true,
        warning: None,
        parsed: None,
        axtree_text: None,
        imperative_tools: Vec::new(),
        capture_meta: meta.capture_meta,
        pending_pdf_cache: None,
        mirror_metadata: meta.mirror_metadata,
        navigational_links: meta
            .navigational_links
            .unwrap_or_default()
            .into_iter()
            .filter_map(|link| Some((url::Url::parse(&link.0).ok()?, link.1, link.2)))
            .collect(),
    }))
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn try_daemon_digest_lookup(
    _ctx: &RuntimeContext,
    _parsed: &url::Url,
    _host: &str,
    _render_mode: RenderMode,
    _source_mode: SourceMode,
    _accept_class: AcceptClass,
    _wait_for_selector: Option<&str>,
    _reveal: crate::extract::RevealPolicy,
    _scroll_steps: usize,
    _respect_robots: bool,
    _capture_axtree: bool,
    _no_cache: bool,
    _public_only: bool,
    _collect_links: bool,
    _evidence_capture: bool,
    _static_probe: bool,
    _has_override_client: bool,
    _expected_sha256: Option<&str>,
    _max_bytes: usize,
    _pdf_max_body_bytes: Option<usize>,
) -> std::result::Result<Option<AcquiredPage>, FetchError> {
    Ok(None)
}

#[cfg(unix)]
fn digest_buffer_page_evidence(page: &AcquiredPage) -> Option<&HttpCacheEvidence> {
    if page.cached
        || page.status_code != 200
        || page.content_outcome != ContentOutcome::Complete
        || matches!(page.strategy.as_str(), "cef" | "cdp")
        || page.body.len() > crate::daemon::protocol::MAX_DIGEST_ENTRY_BYTES
    {
        return None;
    }
    let ev = page.cache_evidence.as_ref()?;
    if !ev.cache_evidence_complete
        || ev.any_no_store
        || matches!(
            ev.first_refusal,
            Some(
                PublicCaptureRefusal::NoStore
                    | PublicCaptureRefusal::AuthenticatedRequest
                    | PublicCaptureRefusal::InvalidCacheControl
                    | PublicCaptureRefusal::IncompleteHeaders
            )
        )
        || cache_control_forbids_digest_buffer(&ev.cache_control)
    {
        return None;
    }
    Some(ev)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn maybe_store_daemon_digest(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    accept_class: AcceptClass,
    wait_for_selector: Option<&str>,
    reveal: crate::extract::RevealPolicy,
    scroll_steps: usize,
    capture_axtree: bool,
    no_cache: bool,
    evidence_capture: bool,
    static_probe: bool,
    has_override_client: bool,
    expected_sha256: Option<&str>,
    page: &mut AcquiredPage,
) {
    let Some(ev) = digest_buffer_page_evidence(page) else {
        return;
    };
    if !matches!(
        digest_buffer_eligible(
            ctx,
            parsed,
            no_cache,
            capture_axtree,
            evidence_capture,
            static_probe,
            has_override_client,
        ),
        Ok(true)
    ) {
        return;
    }
    let req_url = digest_buffer_request_url(parsed);
    let extract_base_str = page.extract_base_url.as_ref().map(|u| u.to_string());
    let redirect_urls = ev.redirect_urls.clone();
    let verified_public_egress = ev.verified_public_egress;
    let markdown_discovery_checked = ev.markdown_discovery_checked;
    if !cache_urls_safe(
        &req_url,
        &page.final_url,
        extract_base_str.as_deref(),
        &redirect_urls,
    ) {
        return;
    }
    if let Ok(final_parsed) = url::Url::parse(&page.final_url) {
        if !matches!(ctx.web_bot_auth_signer_for_url(&final_parsed), Ok(None)) {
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
        request_url: req_url.clone(),
        final_url: page.final_url.clone(),
        extract_base_url: extract_base_str,
        status_code: page.status_code,
        content_type: page.content_type.clone(),
        strategy: page.strategy.clone(),
        verified_public_egress,
        markdown_discovery_checked,
        redirect_urls,
        had_redirects,
        mirror_metadata: page.mirror_metadata.clone(),
        navigational_links: (page.strategy == "markdown_mirror")
            .then(|| cache_navigation(&page.navigational_links)),
        capture_meta: page.capture_meta.clone(),
    };
    let proxy_key = crate::daemon::protocol::storage_key(ctx.config.proxy.explicit_url());
    let class_key = digest_buffer_class_key(accept_class, reveal, scroll_steps, wait_for_selector);
    crate::daemon::client::daemon_digest_store(
        &ctx.config.state_dir,
        &proxy_key,
        &req_url,
        &class_key,
        &digest,
        &page.body,
        &meta,
    )
    .await;
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn maybe_store_daemon_digest(
    _ctx: &RuntimeContext,
    _parsed: &url::Url,
    _accept_class: AcceptClass,
    _wait_for_selector: Option<&str>,
    _reveal: crate::extract::RevealPolicy,
    _scroll_steps: usize,
    _capture_axtree: bool,
    _no_cache: bool,
    _evidence_capture: bool,
    _static_probe: bool,
    _has_override_client: bool,
    _expected_sha256: Option<&str>,
    _page: &mut AcquiredPage,
) {
}

#[cfg(all(test, unix))]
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
            axtree_text: None,
            imperative_tools: Vec::new(),
            capture_meta: Default::default(),
            pending_pdf_cache: None,
            mirror_metadata: None,
            navigational_links: Vec::new(),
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

        // Even if a CEF record were somehow present, metadata compatibility rejects it for all modes.
        let cef_meta = crate::daemon::protocol::DigestBufferMetadata {
            request_url: "https://example.org/doc".into(),
            final_url: "https://example.org/doc".into(),
            extract_base_url: None,
            status_code: 200,
            content_type: Some("text/html".into()),
            strategy: "cef".into(),
            verified_public_egress: false,
            markdown_discovery_checked: true,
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
                ),
                "CEF digest entry must not be compatible with {mode:?}"
            );
        }
    }

    #[test]
    fn combined_no_store_under_set_cookie_is_refused_by_digest_buffer() {
        use crate::fetch::representation::combine_evidence;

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

        combine_evidence(&mut mirror_ev, &html_ev);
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
        combine_evidence(&mut private_mirror, &cookie_only_html);
        assert_eq!(
            private_mirror.first_refusal,
            Some(PublicCaptureRefusal::SetCookie)
        );
        assert!(!private_mirror.any_no_store);
        assert!(
            digest_buffer_page_evidence(&sample_page("markdown_mirror", Some(private_mirror)))
                .is_some(),
            "Set-Cookie + private without no-store should remain eligible for digest buffer"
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
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::fetch::acquire::{acquire_page, AcquisitionMode};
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
            None,
            &parsed,
            RenderMode::Cronet,
            SourceMode::Auto,
            None,
            false,
            false,
            crate::extract::RevealPolicy::None,
            0,
            false,
            false,
            None,
            false,
            None,
            AcquisitionMode::Standard,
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
}
