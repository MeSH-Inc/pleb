use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    execute_ctx_http_get, parse_http_url, resolve_target_url, sanitize_diagnostic_origin,
    sha256_hex, AcquiredPage, ContentOutcome, FetchError, FetchOptions, FetchOutput,
    PendingPdfCacheCommit,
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

fn ensure_public_only_url(url: &url::Url) -> std::result::Result<(), FetchError> {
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

    if respect_robots
        && !ctx
            .robots
            .is_allowed_with_policy(ctx.robots_client(), effective.as_str(), public_only)
            .await
    {
        return Err(FetchError::RobotsDisallowed {
            host,
            url: effective.to_string(),
        });
    }

    Ok((effective, host))
}

fn page_cache_url_allowed(ctx: &RuntimeContext, target: &url::Url) -> bool {
    if !target.username().is_empty() || target.password().is_some() {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    ctx.config.allow_local_page_cache_for_tests || !crate::policy::is_local_or_private_host(host)
}

fn page_cache_phase_a_eligible(
    ctx: &RuntimeContext,
    parsed: &url::Url,
    render_mode: RenderMode,
    no_cache: bool,
    capture_axtree: bool,
    reveal: crate::transport::RevealPolicy,
    scroll_steps: usize,
) -> std::result::Result<bool, FetchError> {
    if ctx.is_authenticated()
        || no_cache
        || !matches!(render_mode, RenderMode::Auto | RenderMode::Cronet)
        || capture_axtree
        || reveal != crate::transport::RevealPolicy::None
        || scroll_steps > 0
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

fn page_cache_accept_and_encoding(
    ctx: &RuntimeContext,
    accept_markdown: bool,
) -> (&'static str, &'static str) {
    let accept = if accept_markdown {
        crate::transport::MARKDOWN_ACCEPT_HEADER
    } else {
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8"
    };
    let encoding = if ctx.client.transport_name() == "cronet" {
        "gzip, deflate, br, zstd"
    } else {
        "gzip, deflate, br"
    };
    (accept, encoding)
}

async fn check_cached_robots(
    ctx: &RuntimeContext,
    entry: &crate::policy::page_cache::CachedPageEntry,
    fallback_host: &str,
    respect_robots: bool,
    public_only: bool,
) -> std::result::Result<(), FetchError> {
    if !respect_robots {
        return Ok(());
    }
    let fresh_since = Some(Instant::now());
    for candidate in std::iter::once(entry.request_url.as_str())
        .chain(std::iter::once(entry.final_url.as_str()))
        .chain(entry.extract_base_url.as_deref())
    {
        if !ctx
            .robots
            .is_allowed_since(ctx.robots_client(), candidate, public_only, fresh_since)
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
    entry: crate::policy::page_cache::CachedPageEntry,
) -> AcquiredPage {
    let extract_base_url = entry
        .extract_base_url
        .as_deref()
        .and_then(|s| url::Url::parse(s).ok());
    AcquiredPage {
        body: entry.body,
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
        navigational_links: entry
            .navigational_links
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(url, title)| Some((url::Url::parse(&url).ok()?, title)))
            .collect(),
    }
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn try_fetch_raw_source(
    ctx: &RuntimeContext,
    original_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    mut discovered_links: Option<&mut super::NavigationLinks>,
) -> std::result::Result<Option<FetchOutput>, FetchError> {
    let mut discover = |body: &str, content_type: Option<&str>| {
        if let Some(links) = discovered_links.as_deref_mut() {
            if matches!(candidate.kind, RawSourceKind::Markdown)
                || is_markdown_content_type(content_type)
            {
                *links = super::extract_markdown_links_with_titles(body, effective_url);
            }
        }
    };
    // Spec §4.1: skip off-origin raw-source rewrites before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&candidate.raw_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    let raw_str = candidate.raw_url.as_str();
    if options.respect_robots
        && !ctx
            .robots
            .is_allowed_with_policy(ctx.robots_client(), raw_str, options.public_only)
            .await
    {
        return Ok(None);
    }

    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let cache_eligible = page_cache_phase_a_eligible(
        ctx,
        &candidate.raw_url,
        options.render,
        options.no_cache,
        false,
        options.reveal,
        options.scroll_steps,
    )?;
    if options.public_only {
        ensure_public_only_url(&candidate.raw_url)?;
    }
    let (accept_hdr, accept_enc) = page_cache_accept_and_encoding(ctx, false);
    let effective_accept_enc = if options.public_only {
        "gzip, deflate, br"
    } else {
        accept_enc
    };
    let cache_key = cache_eligible.then(|| {
        crate::policy::PageCacheKey::build(
            &candidate.raw_url,
            options.source,
            options.apply_rewrites,
            accept_hdr,
            effective_accept_enc,
            crate::transport::chrome_user_agent(),
            options.public_only,
        )
        .key_hex()
    });
    let mut cache_gen = None;
    let mut stale_entry = None;

    if let Some(ref key_hex) = cache_key {
        let now = crate::policy::page_cache::now_unix_secs();
        let (lookup, gen) = ctx.page_cache.lookup_with_generation(key_hex, now);
        cache_gen = Some(gen);
        match lookup {
            crate::policy::PageCacheLookup::Fresh(entry) => {
                check_cached_robots(
                    ctx,
                    &entry,
                    candidate.raw_url.host_str().unwrap_or(""),
                    options.respect_robots,
                    options.public_only,
                )
                .await?;
                if entry.body.len() <= max_bytes {
                    let body = crate::extract::decode_text_bytes(
                        &entry.body,
                        entry.content_type.as_deref(),
                    );
                    discover(&body, entry.content_type.as_deref());
                    let raw_final_url = url::Url::parse(&entry.final_url)
                        .unwrap_or_else(|_| candidate.raw_url.clone());
                    let extracted = match candidate.kind {
                        RawSourceKind::Code { language }
                            if !is_markdown_content_type(entry.content_type.as_deref()) =>
                        {
                            extract::wrap_raw_code_document(
                                &candidate.filename,
                                &body,
                                language,
                                &options.extract,
                            )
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
                    let acquired_sha256 = sha256_hex(&entry.body);
                    let content_bytes = extracted.content.len();
                    return Ok(Some(FetchOutput {
                        url: original_url.to_string(),
                        final_url: effective_url.to_string(),
                        representation_url: Some(entry.final_url),
                        status_code: entry.status_code,
                        content_type: entry.content_type,
                        title: extracted.title.or_else(|| Some(candidate.filename.clone())),
                        content: extracted.content,
                        content_bytes,
                        strategy: "raw_source".to_string(),
                        content_outcome: ContentOutcome::Complete,
                        acquired_sha256,
                        escalated: false,
                        cached: true,
                        truncated: extracted.truncated,
                        next_offset: extracted.next_offset,
                        slice_origin: extracted.slice_origin,
                        pre_slice_sections: extracted.pre_slice_sections,
                        timing_ms: start.elapsed().as_millis() as u64,
                        warning: extracted.warning,
                        resources: extracted.resources,
                        tools: extracted.tools,
                        ui_gates: extracted.ui_gates,
                    }));
                }
            }
            crate::policy::PageCacheLookup::Stale(entry) => {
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
            crate::policy::PageCacheLookup::Miss => {}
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
    let mut resp = match execute_ctx_http_get(
        ctx,
        &ctx.client,
        req_url,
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

    let mut skip_cache_admit = false;
    if sent_validators && (resp.status == 304 || matches!(resp.status, 301 | 302 | 303 | 307 | 308))
    {
        if resp.status == 304 && resp.final_url == req_url {
            if let (Some(stale), Some(key_hex), Some(gen)) =
                (stale_entry.as_ref(), cache_key.as_ref(), cache_gen)
            {
                if let Ok(Some(refreshed)) = ctx.page_cache.refresh_on_304(
                    gen,
                    key_hex,
                    stale,
                    &resp.cache_evidence,
                    crate::policy::page_cache::now_unix_secs(),
                ) {
                    check_cached_robots(
                        ctx,
                        &refreshed,
                        candidate.raw_url.host_str().unwrap_or(""),
                        options.respect_robots,
                        options.public_only,
                    )
                    .await?;
                    if refreshed.body.len() <= max_bytes {
                        let body = crate::extract::decode_text_bytes(
                            &refreshed.body,
                            refreshed.content_type.as_deref(),
                        );
                        discover(&body, refreshed.content_type.as_deref());
                        let raw_final_url = url::Url::parse(&refreshed.final_url)
                            .unwrap_or_else(|_| candidate.raw_url.clone());
                        let extracted = match candidate.kind {
                            RawSourceKind::Code { language }
                                if !is_markdown_content_type(refreshed.content_type.as_deref()) =>
                            {
                                extract::wrap_raw_code_document(
                                    &candidate.filename,
                                    &body,
                                    language,
                                    &options.extract,
                                )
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
                        let acquired_sha256 = sha256_hex(&refreshed.body);
                        let content_bytes = extracted.content.len();
                        return Ok(Some(FetchOutput {
                            url: original_url.to_string(),
                            final_url: effective_url.to_string(),
                            representation_url: Some(refreshed.final_url),
                            status_code: 200,
                            content_type: refreshed.content_type,
                            title: extracted.title.or_else(|| Some(candidate.filename.clone())),
                            content: extracted.content,
                            content_bytes,
                            strategy: "raw_source".to_string(),
                            content_outcome: ContentOutcome::Complete,
                            acquired_sha256,
                            escalated: false,
                            cached: true,
                            truncated: extracted.truncated,
                            next_offset: extracted.next_offset,
                            slice_origin: extracted.slice_origin,
                            pre_slice_sections: extracted.pre_slice_sections,
                            timing_ms: start.elapsed().as_millis() as u64,
                            warning: extracted.warning,
                            resources: extracted.resources,
                            tools: extracted.tools,
                            ui_gates: extracted.ui_gates,
                        }));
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
        stale_entry = None;
        let hop_disqualified =
            crate::policy::page_cache::is_hop_evidence_disqualifying(&resp.cache_evidence);
        let hop_set_cookie = resp.cache_evidence.had_set_cookie_any_hop;
        let uncond_opts = RequestHeaderOptions {
            stateless_anonymous: cache_eligible,
            public_only: options.public_only,
            ..Default::default()
        };
        resp = match execute_ctx_http_get(
            ctx,
            &ctx.client,
            raw_str,
            ctx.config.timeout,
            max_bytes,
            &uncond_opts,
            RequestPurpose::TopLevelNavigation,
            authorized_origin,
            None,
        )
        .await
        {
            Ok(mut r) => {
                r.cache_evidence.had_set_cookie_any_hop |= hop_set_cookie;
                r.cache_evidence.disqualified_any_hop |= hop_disqualified;
                r
            }
            Err(_) => return Ok(None),
        };
    }

    if options.respect_robots
        && resp.final_url != raw_str
        && !ctx
            .robots
            .is_allowed_with_policy(ctx.robots_client(), &resp.final_url, options.public_only)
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

    if resp.status >= 400 || resp.is_html() {
        return Ok(None);
    }
    if extract::detect_binary_content(resp.content_type.as_deref(), &resp.body).is_some()
        || extract::detect_binary_content(None, &resp.body).is_some()
    {
        return Ok(None);
    }

    if !skip_cache_admit {
        if let (Some(key_hex), Some(gen)) = (cache_key.as_ref(), cache_gen) {
            if resp.status == 200 && can_admit_final_urls(ctx, &resp.final_url, None) {
                let stored = ctx
                    .page_cache
                    .store(
                        gen,
                        stale_entry.as_ref().map(|e| e.revision),
                        key_hex,
                        &crate::policy::PageCacheStoreInput {
                            request_url: candidate.raw_url.to_string(),
                            final_url: resp.final_url.clone(),
                            extract_base_url: None,
                            navigational_links: None,
                            status_code: resp.status,
                            content_type: resp.content_type.clone(),
                            strategy: "raw_source".to_string(),
                            content_outcome: ContentOutcome::Complete,
                            body: resp.body.clone(),
                        },
                        &resp.cache_evidence,
                        crate::policy::page_cache::now_unix_secs(),
                    )
                    .unwrap_or(false);
                if !stored {
                    if let Some(ref stale) = stale_entry {
                        let _ = ctx
                            .page_cache
                            .evict_if_matches(gen, key_hex, stale.revision);
                    }
                }
            } else if let Some(ref stale) = stale_entry {
                let _ = ctx
                    .page_cache
                    .evict_if_matches(gen, key_hex, stale.revision);
            }
        }
    }

    let body = resp.text();
    discover(&body, resp.content_type.as_deref());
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
        final_url: effective_url.to_string(),
        representation_url: Some(resp.final_url),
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
        slice_origin: extracted.slice_origin,
        pre_slice_sections: extracted.pre_slice_sections,
        timing_ms,
        warning: extracted.warning,
        resources: extracted.resources,
        tools: extracted.tools,
        ui_gates: extracted.ui_gates,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_validated_mirror(
    ctx: &RuntimeContext,
    mirror_url: url::Url,
    authorized_origin: Option<&CanonicalOrigin>,
    respect_robots: bool,
    max_bytes: usize,
    allow_plain_text: bool,
    stateless_anonymous: bool,
    public_only: bool,
) -> std::result::Result<
    Option<(
        Vec<u8>,
        Option<String>,
        url::Url,
        crate::transport::HttpCacheEvidence,
    )>,
    FetchError,
> {
    if public_only && ensure_public_only_url(&mirror_url).is_err() {
        return Ok(None);
    }
    // Spec §4.1: skip off-origin Markdown mirrors before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&mirror_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    let mut current_mirror = mirror_url.clone();
    let mut mirror_set_cookie_any_hop = false;
    let mut mirror_disqualified_any_hop = false;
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
        if respect_robots
            && !ctx
                .robots
                .is_allowed_with_policy(ctx.robots_client(), current_mirror.as_str(), public_only)
                .await
        {
            return Ok(None);
        }
        let req_opts = RequestHeaderOptions {
            accept_markdown: true,
            stateless_anonymous,
            public_only,
            disable_redirects: true,
            ..Default::default()
        };
        let hop_resp = match execute_ctx_http_get(
            ctx,
            &ctx.client,
            current_mirror.as_str(),
            ctx.config.timeout,
            max_bytes,
            &req_opts,
            RequestPurpose::TopLevelNavigation,
            authorized_origin,
            None,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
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
        mirror_set_cookie_any_hop |= hop_resp.cache_evidence.had_set_cookie_any_hop;
        mirror_disqualified_any_hop |=
            crate::policy::page_cache::is_hop_evidence_disqualifying(&hop_resp.cache_evidence);
        if matches!(hop_resp.status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = hop_resp.location_header.as_deref() else {
                return Ok(None);
            };
            if hop >= 10 {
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
            current_mirror = next_url;
            continue;
        }
        let mut final_resp = hop_resp;
        final_resp.cache_evidence.had_set_cookie_any_hop |= mirror_set_cookie_any_hop;
        final_resp.cache_evidence.disqualified_any_hop |= mirror_disqualified_any_hop;
        resp = Some(final_resp);
        break;
    }
    let Some(resp) = resp else {
        return Ok(None);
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
    let base = url::Url::parse(&resp.final_url).unwrap_or(current_mirror);
    Ok(Some((
        resp.body,
        resp.content_type,
        base,
        resp.cache_evidence,
    )))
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
    stateless_anonymous: bool,
    public_only: bool,
) -> std::result::Result<
    Option<(
        Vec<u8>,
        Option<String>,
        url::Url,
        crate::transport::HttpCacheEvidence,
    )>,
    FetchError,
> {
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
            stateless_anonymous,
            public_only,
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
                stateless_anonymous,
                public_only,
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
    no_cache: bool,
    apply_rewrites: bool,
    public_only: bool,
    authorized_origin: Option<&CanonicalOrigin>,
    collect_links: bool,
) -> std::result::Result<AcquiredPage, FetchError> {
    let start = Instant::now();
    if public_only {
        ensure_public_only_url(parsed)?;
    }
    let url_str = parsed.as_str();
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("missing host".to_string()))?;

    let rule = ctx.rules.get(host);
    let cached = ctx.site_cache.get(host);
    let cef_available = !public_only && ctx.cef.is_available();
    let cdp_renderer = if public_only {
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

    let plan = if public_only || (ctx.is_authenticated() && render_mode != RenderMode::Cdp) {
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
                if is_non_fallback_render_error(&err) || !plan.allow_cronet_fallback {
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
                if is_non_fallback_render_error(&err)
                    || matches!(err, FetchError::CefUnavailable(_))
                    || !plan.allow_cronet_fallback
                {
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

    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let pdf_max_body_bytes = Some(
        ctx.config
            .max_response_bytes
            .map(|limit| limit.min(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES))
            .unwrap_or(crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES),
    );
    let mut effective_accept_markdown = source_mode == SourceMode::Negotiate
        || (source_mode == SourceMode::Auto && rule.is_some_and(|r| r.accept_markdown));
    let cache_eligible = page_cache_phase_a_eligible(
        ctx,
        parsed,
        render_mode,
        no_cache,
        capture_axtree,
        reveal,
        scroll_steps,
    )?;
    let (accept_hdr, primary_accept_enc) =
        page_cache_accept_and_encoding(ctx, effective_accept_markdown);
    let effective_accept_enc = if public_only {
        "gzip, deflate, br"
    } else {
        primary_accept_enc
    };
    let build_cache_key_for_encoding = |enc: &str| {
        crate::policy::PageCacheKey::build(
            parsed,
            source_mode,
            apply_rewrites,
            accept_hdr,
            enc,
            crate::transport::chrome_user_agent(),
            public_only,
        )
        .key_hex()
    };
    let cache_key = cache_eligible.then(|| build_cache_key_for_encoding(effective_accept_enc));
    let mut cache_gen = None;
    let mut stale_entry = None;

    if let Some(ref key_hex) = cache_key {
        let now = crate::policy::page_cache::now_unix_secs();
        let (lookup, gen) = ctx.page_cache.lookup_with_generation(key_hex, now);
        cache_gen = Some(gen);
        match lookup {
            crate::policy::PageCacheLookup::Fresh(entry)
                if !collect_links
                    || entry.strategy != "markdown_mirror"
                    || entry.navigational_links.is_some() =>
            {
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
                return Ok(cached_entry_to_acquired_page(entry));
            }
            crate::policy::PageCacheLookup::Stale(entry)
                if !collect_links
                    || entry.strategy != "markdown_mirror"
                    || entry.navigational_links.is_some() =>
            {
                check_cached_robots(ctx, &entry, host, respect_robots, public_only).await?;
                stale_entry = Some(entry);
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
    let mut any_hop_set_cookie = false;
    let mut any_hop_disqualified = false;
    let mut network_strategy = if public_only {
        "reqwest"
    } else {
        ctx.client.transport_name()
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
        raw_body,
        body,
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
                    any_hop_disqualified = true;
                }
                if ctx
                    .web_bot_auth_signer_for_url(&cur_parsed)
                    .map_err(FetchError::Transport)?
                    .is_some()
                {
                    any_hop_disqualified = true;
                }
            }
            let send_validators = hop == 0
                && !retried_unconditional
                && stale_entry
                    .as_ref()
                    .is_some_and(|e| e.representation_url() == current_url);
            let req_opts = RequestHeaderOptions {
                accept_markdown: effective_accept_markdown,
                stateless_anonymous: cache_eligible,
                public_only,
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
                    remaining_now.max(Duration::from_millis(1)),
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
            let location_header = resp.location_header.clone();
            let diagnostics = resp.diagnostics.clone();
            let mut cache_evidence = resp.cache_evidence.clone();
            any_hop_set_cookie |= cache_evidence.had_set_cookie_any_hop;
            any_hop_disqualified |=
                crate::policy::page_cache::is_hop_evidence_disqualifying(&cache_evidence);
            cache_evidence.had_set_cookie_any_hop = any_hop_set_cookie;
            cache_evidence.disqualified_any_hop = any_hop_disqualified;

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
                        if respect_robots
                            && !ctx
                                .robots
                                .is_allowed_with_policy(
                                    ctx.robots_client(),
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
                        if let Ok(Some(refreshed)) = ctx.page_cache.refresh_on_304(
                            gen,
                            key_hex,
                            stale,
                            &cache_evidence,
                            crate::policy::page_cache::now_unix_secs(),
                        ) {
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
                            return Ok(cached_entry_to_acquired_page(refreshed));
                        }
                    }
                }
                // 304 lost a revision/eviction race or changed URI: retry unconditionally
                // and skip cache admission so the retry cannot overwrite a newer record or
                // resurrect an evicted entry.
                skip_cache_admit = true;
                stale_entry = None;
                retried_unconditional = true;
                current_url = url_str.to_string();
                continue;
            }

            if respect_robots
                && final_url != url_str
                && !ctx
                    .robots
                    .is_allowed_with_policy(ctx.robots_client(), &final_url, public_only)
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
                        let actual_key = if used_http1_fallback {
                            cache_eligible
                                .then(|| build_cache_key_for_encoding("gzip, deflate, br"))
                        } else {
                            cache_key.clone()
                        };
                        let pending_pdf_cache = match (actual_key, cache_gen) {
                            (Some(key_hex), Some(gen))
                                if !skip_cache_admit
                                    && status == 200
                                    && !retried_406
                                    && can_admit_final_urls(ctx, &final_url, None) =>
                            {
                                let pdf_expected_rev =
                                    if cache_key.as_deref() == Some(key_hex.as_str()) {
                                        stale_entry.as_ref().map(|e| e.revision)
                                    } else {
                                        None
                                    };
                                Some(PendingPdfCacheCommit {
                                    cache_gen: gen,
                                    key_hex,
                                    request_url: url_str.to_string(),
                                    stale_revision: pdf_expected_rev,
                                    evidence: cache_evidence,
                                })
                            }
                            (Some(key_hex), Some(gen)) => {
                                if let Some(ref stale) = stale_entry {
                                    let _ = ctx.page_cache.evict_if_matches(
                                        gen,
                                        &key_hex,
                                        stale.revision,
                                    );
                                }
                                None
                            }
                            _ => None,
                        };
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
                            pending_pdf_cache,
                            navigational_links: Vec::new(),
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

            // Avoid decoding full multi-MiB structured data bodies (JSON/NDJSON/CSV/TSV)
            // during HTML classification; extraction bounds raw bytes before UTF-8 decoding.
            let is_structured_data = !is_html
                && extract::data::detect_data_format(
                    extract::extract_mime(content_type.as_deref()).as_deref(),
                )
                .is_some();
            let body = if is_structured_data {
                let prefix_len = resp.body.len().min(64 * 1024);
                extract::decode_text_bytes(&resp.body[..prefix_len], content_type.as_deref())
            } else {
                resp.text()
            };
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
                    if public_only && ensure_public_only_url(&next_url).is_err() {
                        return Err(FetchError::Transport(anyhow::Error::new(
                            crate::transport::TransportError::new(
                                TransportErrorKind::RedirectBlocked,
                                format!("blocked non-public meta-refresh to {next_url}"),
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
                        if CanonicalOrigin::from_url(&next_url).ok().as_ref() != Some(auth_origin) {
                            break (
                                status,
                                final_url,
                                content_type,
                                link_header,
                                diagnostics,
                                cache_evidence,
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
                            && !ctx
                                .robots
                                .is_allowed_with_policy(ctx.robots_client(), &next_str, public_only)
                                .await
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
                cache_evidence,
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

    let actual_admit_key = if used_http1_fallback {
        cache_eligible.then(|| build_cache_key_for_encoding("gzip, deflate, br"))
    } else {
        cache_key.clone()
    };

    let record_network_page = |body: Vec<u8>,
                               final_url: String,
                               extract_base_url: Option<url::Url>,
                               content_type: Option<String>,
                               strategy: &str,
                               parsed,
                               navigational_links: Vec<(url::Url, Option<String>)>,
                               admit_evidence: &crate::transport::HttpCacheEvidence|
     -> AcquiredPage {
        if !skip_cache_admit {
            if let (Some(key_hex), Some(gen)) = (actual_admit_key.as_ref(), cache_gen) {
                if status == 200
                    && !retried_406
                    && can_admit_final_urls(ctx, &final_url, extract_base_url.as_ref())
                {
                    let expected_revision = if actual_admit_key.as_deref() == cache_key.as_deref() {
                        stale_entry.as_ref().map(|e| e.revision)
                    } else {
                        None
                    };
                    let stored = ctx
                        .page_cache
                        .store(
                            gen,
                            expected_revision,
                            key_hex,
                            &crate::policy::PageCacheStoreInput {
                                request_url: url_str.to_string(),
                                final_url: final_url.clone(),
                                extract_base_url: extract_base_url.as_ref().map(|u| u.to_string()),
                                navigational_links: (strategy == "markdown_mirror").then(|| {
                                    navigational_links
                                        .iter()
                                        .map(|(url, title)| (url.to_string(), title.clone()))
                                        .collect()
                                }),
                                status_code: status,
                                content_type: content_type.clone(),
                                strategy: strategy.to_string(),
                                content_outcome: ContentOutcome::Complete,
                                body: body.clone(),
                            },
                            admit_evidence,
                            crate::policy::page_cache::now_unix_secs(),
                        )
                        .unwrap_or(false);
                    if !stored {
                        if let Some(ref stale) = stale_entry {
                            if let Some(orig_key) = cache_key.as_ref() {
                                let _ =
                                    ctx.page_cache
                                        .evict_if_matches(gen, orig_key, stale.revision);
                            }
                        }
                    }
                } else if let Some(ref stale) = stale_entry {
                    if let Some(orig_key) = cache_key.as_ref() {
                        let _ = ctx
                            .page_cache
                            .evict_if_matches(gen, orig_key, stale.revision);
                    }
                }
            }
        }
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
            pending_pdf_cache: None,
            navigational_links,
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
                    Vec::new(),
                    &cache_evidence,
                ));
            }

            if source_mode != SourceMode::None && status == 200 && is_html {
                if let Some((
                    mirror_body,
                    mirror_content_type,
                    mirror_base_url,
                    mut mirror_evidence,
                )) = try_fetch_markdown_mirror(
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
                    cache_eligible,
                    public_only,
                )
                .await?
                {
                    let nav_base = url::Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
                    let mut nav_bytes = 0;
                    let nav_links = parsed_html
                        .get_or_insert_with(|| ParsedHtml::parse(&body))
                        .links_with_titles(&nav_base)
                        .into_iter()
                        .take(256)
                        .take_while(|(url, title)| {
                            nav_bytes += serde_json::to_vec(&(url.as_str(), title))
                                .map_or(32 * 1024, |link| link.len() + 1);
                            nav_bytes <= 32 * 1024
                        })
                        .collect();
                    // Propagate ALL hop disqualifications (Set-Cookie, private, no-store,
                    // unsupported Vary, incomplete evidence) from the initial HTML hop into mirror cache admission.
                    mirror_evidence.had_set_cookie_any_hop |= cache_evidence.had_set_cookie_any_hop;
                    mirror_evidence.disqualified_any_hop |=
                        crate::policy::page_cache::is_hop_evidence_disqualifying(&cache_evidence);
                    return Ok(record_network_page(
                        mirror_body,
                        final_url,
                        Some(mirror_base_url),
                        mirror_content_type.or_else(|| Some("text/markdown".to_string())),
                        "markdown_mirror",
                        None,
                        nav_links,
                        &mirror_evidence,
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
                Vec::new(),
                &cache_evidence,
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
                            if is_non_fallback_render_error(&err) {
                                return Err(err);
                            }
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
                                if is_non_fallback_render_error(&err) {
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
                pending_pdf_cache: None,
                navigational_links: Vec::new(),
            })
        }
        ResponseClassification::Blocked { status, reason } => {
            // A challenge or HTTP error the renderer observed at the target is the verdict;
            // any other render failure keeps the original network block.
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
                    match try_cef_escalation(ctx, host, start, &final_url, effective_selector).await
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
                pending_pdf_cache: None,
                navigational_links: Vec::new(),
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
            pending_pdf_cache: None,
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
            pending_pdf_cache: None,
            navigational_links: Vec::new(),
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
            pending_pdf_cache: None,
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
