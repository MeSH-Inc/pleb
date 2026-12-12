use std::time::Instant;

use super::cache::{
    can_admit_final_urls, check_cached_robots, evict_stale, page_cache_phase_a_eligible,
    revalidate_cached_page,
};
use super::escalation::map_transport_error;
use super::{
    ensure_public_only_url, execute_acquisition_get, is_terminal_acquisition_error,
    map_acquisition_error, probe_is_binary_or_html, validate_capture_url, AcquisitionMode,
};
use crate::auth::storage_state::CanonicalOrigin;
use crate::context::RuntimeContext;
use crate::extract;
use crate::fetch::representation::{combine_evidence, raw_forge_draft};
use crate::fetch::{
    acquired_digest, sha256_hex, verify_acquired_digest, AcquiredRepresentation, ContentOutcome,
    FetchError, FetchOptions, FetchOutput, NavigationLinks, ProjectionRecipe,
};
use crate::policy::page_cache::{now_unix_secs, AcceptClass};
use crate::policy::{
    is_markdown_content_type, is_mirror_acceptable_content_type, PageCacheKey, RawSourceCandidate,
    RawSourceKind, RenderMode, SiteCache, SourceMode,
};
use crate::transport::{
    transport_error_kind, RequestHeaderOptions, TransportClient, TransportErrorKind,
    DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
};

#[allow(clippy::too_many_arguments)]
pub(in crate::fetch) async fn try_fetch_raw_source(
    ctx: &RuntimeContext,
    requested_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    discovered_links: Option<&mut NavigationLinks>,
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
pub(in crate::fetch) async fn acquire_raw_source(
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
pub(super) fn raw_representation(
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
            content_type: Some(crate::fetch::representation::data_content_type(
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
    discovered_links: Option<&mut NavigationLinks>,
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
            *links = crate::fetch::extract_markdown_links_with_titles(&body, effective_url);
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
        crate::fetch::sanitize_authenticated_extraction_warning(document);
    }
    document.filter_resources(&options.extract.resource_kinds);
    let missing_resources = crate::fetch::enrich_document_resources(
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
        options.tools == crate::fetch::ToolPolicy::Manifest,
        ctx.is_authenticated(),
    );
    crate::fetch::merge_warning(
        &mut extracted.warning,
        crate::fetch::missing_resources_warning(&missing_resources, ctx.is_authenticated()),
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

pub(super) struct MarkdownMirror {
    pub(super) self_request: bool,
    pub(super) lookup: Option<(String, u64, Option<u64>)>,
    pub(super) cached: bool,
    pub(super) body: Vec<u8>,
    pub(super) content_type: Option<String>,
    pub(super) url: url::Url,
    pub(super) cache_evidence: crate::transport::HttpCacheEvidence,
    pub(super) fresh_digest: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_validated_mirror(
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
pub(super) async fn try_fetch_markdown_mirror(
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
