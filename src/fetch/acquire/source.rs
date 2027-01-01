use std::time::Instant;

use super::cache::{
    can_admit_final_urls, check_cached_robots, evaluate_revalidation_transition,
    evict_cache_observation, page_cache_phase_a_eligible, replay_cache_evidence,
    CacheRevalidationState, RevalidationCheck, RevalidationTransition,
};
use super::escalation::map_transport_error;
use super::{
    blocked_redirect, check_robots_url, ensure_public_only_url, execute_acquisition_get,
    is_terminal_acquisition_error, map_acquisition_error, probe_is_binary_or_html,
    validate_capture_url, AcquisitionGet, AcquisitionMode, ResponseClassification,
};
use crate::auth::storage_state::CanonicalOrigin;
use crate::calendar::now_unix_secs;
use crate::extract;
use crate::fetch::representation::{prepare_representation_draft, RepresentationInputs};
use crate::fetch::{
    sha256_hex, verify_acquired_digest, AcquiredPage, AcquiredRepresentation, ContentOutcome,
    FetchError, FetchOptions, FetchOutput, NavigationLinks, ProjectionRecipe,
};
use crate::http_evidence::HttpCacheEvidence;
use crate::policy::page_cache::{
    AcceptClass, CacheCommit, CacheObservation, CacheWriteDisposition,
};
use crate::policy::{
    is_markdown_content_type, is_mirror_acceptable_content_type, FeedRewriteCandidate,
    PageCacheKey, RawSourceCandidate, RawSourceKind, RenderMode, SiteCache, SourceMode,
};
use crate::runtime::Acquisition;
#[cfg(test)]
use crate::runtime::RuntimeContext;
use crate::transport::{
    transport_error_kind, RequestHeaderOptions, TransportClient, TransportErrorKind,
    DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
};

pub(in crate::fetch) struct RawSourceRequest<'a> {
    pub(in crate::fetch) override_client: Option<&'a TransportClient>,
    pub(in crate::fetch) original_url: &'a str,
    pub(in crate::fetch) effective_url: &'a url::Url,
    pub(in crate::fetch) candidate: &'a RawSourceCandidate,
    pub(in crate::fetch) options: &'a FetchOptions,
    pub(in crate::fetch) authorized_origin: Option<&'a CanonicalOrigin>,
    pub(in crate::fetch) mode: AcquisitionMode<'a>,
}

pub(in crate::fetch) async fn try_fetch_raw_source(
    ctx: &dyn Acquisition,
    req: RawSourceRequest<'_>,
    start: Instant,
    discovered_links: Option<&mut NavigationLinks>,
) -> Result<Option<(FetchOutput, usize)>, FetchError> {
    let filename = req.candidate.filename.clone();
    let effective_url = req.effective_url;
    let options = req.options;
    let authorized_origin = req.authorized_origin;
    let Some(representation) = acquire_raw_source(ctx, req).await? else {
        return Ok(None);
    };
    raw_source_output(
        ctx,
        representation,
        RawSourceOutputParams {
            filename: &filename,
            effective_url,
            options,
            authorized_origin,
            start,
            discovered_links,
        },
    )
    .await
    .map(Some)
}

pub(in crate::fetch) async fn acquire_raw_source(
    ctx: &dyn Acquisition,
    req: RawSourceRequest<'_>,
) -> Result<Option<AcquiredRepresentation>, FetchError> {
    let RawSourceRequest {
        override_client,
        original_url,
        effective_url,
        candidate,
        options,
        authorized_origin,
        mode,
    } = req;
    let evidence_capture = mode.is_public_capture();
    // Spec §4.1: skip off-origin raw-source rewrites before any network I/O.
    if let Some(auth_origin) = authorized_origin {
        if CanonicalOrigin::from_url(&candidate.raw_url).ok().as_ref() != Some(auth_origin) {
            return Ok(None);
        }
    }

    let raw_str = candidate.raw_url.as_str();
    let started_at = Instant::now();
    if evidence_capture {
        validate_capture_url(&candidate.raw_url, options.public_only)?;
    }
    if !evidence_capture
        && options.respect_robots
        && check_robots_url(
            ctx,
            raw_str,
            candidate.raw_url.host_str().unwrap_or(""),
            options.public_only,
        )
        .await
        .is_err()
    {
        return Ok(None);
    }

    let max_bytes = ctx
        .max_response_bytes()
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
        && page_cache_phase_a_eligible(ctx, &candidate.raw_url, options.render, options.no_cache)
            .await?;
    if options.public_only {
        ensure_public_only_url(&candidate.raw_url)?;
    }
    let cache_key =
        cache_eligible.then(|| PageCacheKey::build(&candidate.raw_url, AcceptClass::Raw).key_hex());
    let mut cache_state = CacheRevalidationState::default();

    if let Some(ref key_hex) = cache_key {
        let now = now_unix_secs();
        if let Some((lookup, gen, revision)) = ctx.lookup_page(key_hex.clone(), now).await {
            cache_state.observe(gen, revision);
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
                        Some(started_at),
                    )
                    .await?;
                    if entry.body.len() <= max_bytes {
                        let digest = verify_acquired_digest(
                            entry.body_sha256,
                            options.expected_sha256.as_deref(),
                        )?;
                        let cache_evidence = replay_cache_evidence(
                            entry.verified_public_egress,
                            false,
                            entry.redirect_urls,
                        );
                        return Ok(Some(raw_representation(
                            original_url,
                            effective_url,
                            candidate,
                            RawRepresentationData {
                                raw_bytes: entry.body,
                                raw_url: entry.final_url,
                                status_code: entry.status_code,
                                content_type: entry.content_type,
                                acquired_sha256: digest,
                                cache_evidence,
                                cached: true,
                                revalidated: false,
                            },
                        )));
                    }
                }
                crate::policy::PageCacheLookup::Stale(entry)
                    if entry.replay_allowed(options.public_only, options.respect_robots)
                        && entry.supports_conditional_revalidation() =>
                {
                    check_cached_robots(
                        ctx,
                        &entry,
                        candidate.raw_url.host_str().unwrap_or(""),
                        options.respect_robots,
                        options.public_only,
                        Some(started_at),
                    )
                    .await?;
                    cache_state.stale_evict_revision = Some(entry.revision);
                    cache_state.stale_entry = Some(entry);
                }
                crate::policy::PageCacheLookup::Stale(entry) => {
                    cache_state.stale_evict_revision = Some(entry.revision);
                }
                crate::policy::PageCacheLookup::Miss => {
                    cache_state.stale_evict_revision = revision;
                }
                _ => {}
            }
        }
    }
    let sent_validators = cache_state
        .stale_entry
        .as_ref()
        .is_some_and(|e| e.etag.is_some() || e.last_modified.is_some());
    let req_opts = RequestHeaderOptions {
        stateless_anonymous: cache_eligible,
        public_only: options.public_only,
        named_host: candidate.raw_url.host_str().map(str::to_string),
        disable_redirects: sent_validators,
        if_none_match: cache_state
            .stale_entry
            .as_ref()
            .and_then(|e| e.etag.clone()),
        if_modified_since: cache_state
            .stale_entry
            .as_ref()
            .and_then(|e| e.last_modified.clone()),
        ..Default::default()
    };
    let req_url = cache_state
        .stale_entry
        .as_ref()
        .map(|e| e.representation_url().to_string())
        .unwrap_or_else(|| raw_str.to_string());
    let evict_obs = cache_key
        .as_deref()
        .and_then(|key| cache_state.evict_observation(key));
    let map_raw_error = async |err| {
        let error = map_acquisition_error(raw_str, err, max_bytes);
        if matches!(error, FetchError::Challenge { .. }) {
            if let Some(obs) = evict_obs.clone() {
                evict_cache_observation(ctx, obs).await;
            }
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
        &req_url,
        AcquisitionGet {
            timeout: ctx.timeout(),
            max_bytes,
            options: &req_opts,
            authorized_origin,
            mode,
        },
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            if is_terminal_acquisition_error(&err, evidence_capture) {
                return Err(map_raw_error(err).await);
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

    if let Some(stale) = &cache_state.stale_entry {
        resp.cache_evidence
            .redirect_urls
            .splice(..0, stale.redirect_urls.iter().cloned());
    }
    let mut skip_cache_admit = false;
    let revalidation = if sent_validators {
        evaluate_revalidation_transition(
            ctx,
            &mut cache_state,
            RevalidationCheck {
                cache_key: cache_key.as_deref(),
                status: resp.status,
                final_url: &resp.final_url,
                expected_req_url: &req_url,
                evidence: &resp.cache_evidence,
                expected_sha256: options.expected_sha256.as_deref(),
                invalidate_markdown_discovery: false,
            },
        )
        .await?
    } else {
        RevalidationTransition::NotApplicable
    };
    // Raw-source acquisition always retries the original raw URL unconditionally
    // on either a raced/invalidated 304 or a conditional redirect.
    let retry_unconditional = match revalidation {
        RevalidationTransition::NotApplicable => false,
        RevalidationTransition::Refreshed { entry, digest } => {
            if entry.body.len() <= max_bytes {
                let refreshed = *entry;
                let cache_evidence = replay_cache_evidence(
                    refreshed.verified_public_egress,
                    false,
                    refreshed.redirect_urls,
                );
                return Ok(Some(raw_representation(
                    original_url,
                    effective_url,
                    candidate,
                    RawRepresentationData {
                        raw_bytes: refreshed.body,
                        raw_url: refreshed.final_url,
                        status_code: 200,
                        content_type: refreshed.content_type,
                        acquired_sha256: digest,
                        cache_evidence,
                        cached: true,
                        revalidated: true,
                    },
                )));
            }
            skip_cache_admit = true;
            true
        }
        RevalidationTransition::RetryUnconditional {
            skip_cache_admit: skip,
        } => {
            skip_cache_admit = skip;
            true
        }
        RevalidationTransition::FollowRedirect => true,
    };
    if retry_unconditional {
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
            AcquisitionGet {
                timeout: ctx.timeout(),
                max_bytes,
                options: &uncond_opts,
                authorized_origin,
                mode,
            },
        )
        .await
        {
            Ok(mut r) => {
                r.cache_evidence.merge_hop(&resp.cache_evidence);
                r
            }
            Err(err) if is_terminal_acquisition_error(&err, evidence_capture) => {
                return Err(map_raw_error(err).await);
            }
            Err(_) => return Ok(None),
        };
    }

    let (resp, digest) = match crate::fetch::inspect_response(resp, move |resp| {
        let rejected = probe_is_binary_or_html(resp, evidence_capture)?;
        Ok((resp.status == 200 && !resp.is_html() && !rejected).then(|| sha256_hex(&resp.body)))
    })
    .await
    {
        Ok(value) => value,
        Err(err) => {
            cache_state.evict_stale(ctx, cache_key.as_deref()).await;
            return Err(err);
        }
    };
    if !evidence_capture && options.respect_robots && resp.final_url != raw_str {
        check_robots_url(
            ctx,
            &resp.final_url,
            candidate.raw_url.host_str().unwrap_or(""),
            options.public_only,
        )
        .await?;
    }

    let usable = digest.is_some();
    let now = now_unix_secs();
    let can_store = cache_eligible
        && usable
        && can_admit_final_urls(ctx, &resp.final_url, None)
        && ctx.anonymous().is_some_and(|a| {
            a.page_cache.can_admit_store(
                resp.status,
                ContentOutcome::Complete,
                resp.body.len(),
                &resp.cache_evidence,
                now,
            )
        });
    if !can_store {
        cache_state.evict_stale(ctx, cache_key.as_deref()).await;
    }
    let Some(digest) = digest else {
        return Ok(None);
    };
    let digest = verify_acquired_digest(digest, options.expected_sha256.as_deref())?;
    if can_store && !skip_cache_admit {
        if let Some(observation) = cache_key
            .as_deref()
            .and_then(|key| cache_state.observation(key))
        {
            ctx.commit_page(CacheCommit {
                observation,
                disposition: CacheWriteDisposition::Commit {
                    input: &crate::policy::PageCacheStoreInput {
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
                    evidence: &resp.cache_evidence,
                    now_unix: now,
                    body_sha256: &digest,
                    mirror_metadata: None,
                },
            })
            .await;
        }
    }

    Ok(Some(raw_representation(
        original_url,
        effective_url,
        candidate,
        RawRepresentationData {
            raw_bytes: resp.body,
            raw_url: resp.final_url,
            status_code: resp.status,
            content_type: resp.content_type,
            acquired_sha256: digest,
            cache_evidence: resp.cache_evidence,
            cached: false,
            revalidated: false,
        },
    )))
}

pub(super) struct RawRepresentationData {
    pub(super) raw_bytes: Vec<u8>,
    pub(super) raw_url: String,
    pub(super) status_code: u16,
    pub(super) content_type: Option<String>,
    pub(super) acquired_sha256: String,
    pub(super) cache_evidence: HttpCacheEvidence,
    pub(super) cached: bool,
    pub(super) revalidated: bool,
}

pub(super) fn raw_representation(
    requested_url: &str,
    effective_url: &url::Url,
    candidate: &RawSourceCandidate,
    data: RawRepresentationData,
) -> AcquiredRepresentation {
    let RawRepresentationData {
        raw_bytes,
        raw_url,
        status_code,
        content_type,
        acquired_sha256,
        cache_evidence,
        cached,
        revalidated,
    } = data;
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
    let acquisition_source = if revalidated {
        crate::history::AcquisitionSource::Revalidated
    } else if cached {
        crate::history::AcquisitionSource::PageCache
    } else {
        crate::history::AcquisitionSource::Network
    };
    AcquiredRepresentation {
        raw_bytes,
        acquired_sha256,
        requested_url: requested_url.to_owned(),
        representation_url: Some(raw_url),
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
        acquisition_source,
    }
}

struct RawSourceOutputParams<'a> {
    filename: &'a str,
    effective_url: &'a url::Url,
    options: &'a FetchOptions,
    authorized_origin: Option<&'a CanonicalOrigin>,
    start: Instant,
    discovered_links: Option<&'a mut NavigationLinks>,
}

async fn raw_source_output(
    ctx: &dyn Acquisition,
    representation: AcquiredRepresentation,
    params: RawSourceOutputParams<'_>,
) -> Result<(FetchOutput, usize), FetchError> {
    let RawSourceOutputParams {
        filename,
        effective_url,
        options,
        authorized_origin,
        start,
        discovered_links,
    } = params;
    let raw_final_url = super::parse_http_url(
        representation
            .representation_url
            .as_deref()
            .unwrap_or(&representation.final_url),
    )?;
    if !representation.cached {
        ctx.forget_site(&SiteCache::key(effective_url));
    }
    let mut navigation_clipped = false;
    let decoded_markdown = matches!(
        representation.recipe,
        ProjectionRecipe::RawForgeMarkdown { .. }
    )
    .then(|| {
        let (decoded, lossy) = extract::decode_text_bytes_with_status(
            &representation.raw_bytes,
            representation.content_type.as_deref(),
        );
        if let Some(links) = discovered_links {
            let navigation = crate::fetch::extract_markdown_links_with_titles(
                &decoded,
                effective_url,
                Vec::new(),
            );
            navigation_clipped = navigation.omitted;
            *links = navigation.links;
        }
        (decoded, lossy)
    });
    let (mut draft, _) = prepare_representation_draft(
        &representation.recipe,
        &representation.raw_bytes,
        representation.content_type.as_deref(),
        &options.extract,
        RepresentationInputs {
            decoded: decoded_markdown
                .as_ref()
                .map(|(text, lossy)| (text.as_ref(), *lossy)),
            preserve_forge_structured_source: true,
            ..Default::default()
        },
    )?;
    let document = &mut draft.document;
    document.note_expansion_limits(navigation_clipped, false);
    if ctx.is_authenticated() {
        crate::fetch::sanitize_authenticated_extraction_warning(document);
    }
    document.filter_resources(&options.extract.resource_kinds);
    let enriched = crate::fetch::enrich_document_resources(
        ctx,
        &raw_final_url,
        authorized_origin,
        &mut document.content,
        &mut document.resources,
        &mut document.warning,
        options,
    )
    .await?;
    document.mark_incomplete(enriched.completeness);
    let proj_ctx = extract::ProjectionContext::acquired(
        true,
        Some(representation.acquired_sha256.clone()),
        ctx.is_authenticated(),
        options.resources == crate::policy::ResourcePolicy::Manifest,
    );
    let mut extracted = draft.finish(&options.extract, &proj_ctx);
    crate::fetch::merge_warning(
        &mut extracted.warning,
        crate::fetch::missing_resources_warning(&enriched.missing_explicit, ctx.is_authenticated()),
    );
    extracted.title = extracted.title.or_else(|| Some(filename.to_owned()));
    let raw_bytes = representation.raw_bytes.len();
    let out = representation.into_output(ContentOutcome::Complete, false, start, extracted);
    Ok((out, raw_bytes))
}

pub(super) struct MarkdownMirror {
    pub(super) self_request: bool,
    pub(super) lookup: Option<CacheObservation>,
    pub(super) cached: bool,
    pub(super) body: Vec<u8>,
    pub(super) body_sha256: Option<String>,
    pub(super) content_type: Option<String>,
    pub(super) url: url::Url,
    pub(super) cache_evidence: HttpCacheEvidence,
}

pub(super) struct MirrorFetchRequest<'a> {
    pub(super) mirror_url: url::Url,
    pub(super) authorized_origin: Option<&'a CanonicalOrigin>,
    pub(super) respect_robots: bool,
    pub(super) max_bytes: usize,
    pub(super) allow_plain_text: bool,
    pub(super) self_request: bool,
    pub(super) stateless_anonymous: bool,
    pub(super) public_only: bool,
    pub(super) mode: AcquisitionMode<'a>,
    /// The host of the page that chose `mirror_url`.
    pub(super) page_host: &'a str,
}

pub(super) struct MirrorDiscoveryRequest<'a> {
    pub(super) requested: &'a url::Url,
    pub(super) final_url: &'a str,
    pub(super) advertised: Option<url::Url>,
    pub(super) already_negotiated: bool,
    pub(super) source_mode: SourceMode,
    pub(super) respect_robots: bool,
    pub(super) max_bytes: usize,
    pub(super) authorized_origin: Option<&'a CanonicalOrigin>,
    pub(super) stateless_anonymous: bool,
    pub(super) public_only: bool,
    pub(super) mode: AcquisitionMode<'a>,
}

pub(super) async fn fetch_validated_mirror(
    ctx: &dyn Acquisition,
    client: &TransportClient,
    req: MirrorFetchRequest<'_>,
) -> Result<Option<MarkdownMirror>, FetchError> {
    let MirrorFetchRequest {
        mirror_url,
        authorized_origin,
        respect_robots,
        max_bytes,
        allow_plain_text,
        self_request,
        stateless_anonymous,
        public_only,
        mode,
        page_host,
    } = req;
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
        && page_cache_phase_a_eligible(ctx, &mirror_url, RenderMode::Cronet, false).await?
    {
        let key = PageCacheKey::build(&mirror_url, AcceptClass::MarkdownNegotiate).key_hex();
        if let Some((lookup, generation, revision)) =
            ctx.lookup_page(key.clone(), now_unix_secs()).await
        {
            mirror_lookup = Some(CacheObservation::new(generation, key, revision));
            if let crate::policy::PageCacheLookup::Fresh(entry) = lookup {
                if entry.replay_allowed(public_only, respect_robots)
                    && entry.strategy == "markdown_negotiated"
                    && entry.body.len() <= max_bytes
                    && entry.final_url == mirror_url.as_str()
                    && (is_markdown_content_type(entry.content_type.as_deref())
                        || (allow_plain_text
                            && is_mirror_acceptable_content_type(entry.content_type.as_deref())))
                    && !extract::has_positive_html_prefix(
                        &entry.body,
                        entry.content_type.as_deref(),
                    )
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
                        None,
                    )
                    .await?;
                    return Ok(Some(MarkdownMirror {
                        self_request,
                        lookup: None,
                        cached: true,
                        url: mirror_url,
                        body: entry.body,
                        body_sha256: Some(entry.body_sha256),
                        content_type: entry.content_type,
                        // Never renew a cached mirror's TTL via the HTML alias.
                        cache_evidence: Default::default(),
                    }));
                }
            }
        }
    }
    let mut current_mirror = mirror_url.clone();
    let mut previous_mirror_evidence = None;
    let mut resp = None;
    for hop in 0..=10usize {
        if public_only && ensure_public_only_url(&current_mirror).is_err() {
            return Err(blocked_redirect(format!(
                "blocked non-public mirror URL: {current_mirror}"
            )));
        }
        if !evidence_capture && respect_robots {
            let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
            if robots_client
                .check_destination(&current_mirror, page_host)
                .await
                .is_err()
            {
                return Ok(None);
            }
            if !ctx
                .robots()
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
            named_host: Some(page_host.to_string()),
            disable_redirects: true,
            ..Default::default()
        };
        let mut hop_resp = match execute_acquisition_get(
            ctx,
            client,
            current_mirror.as_str(),
            AcquisitionGet {
                timeout: ctx.timeout(),
                max_bytes,
                options: &req_opts,
                authorized_origin,
                mode,
            },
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
            hop_resp.cache_evidence.merge_hop(&previous);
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
            if let Some(old_obs) = mirror_lookup.take() {
                let generation = old_obs.generation;
                evict_cache_observation(ctx, old_obs).await;
                if page_cache_phase_a_eligible(ctx, &next_url, RenderMode::Cronet, false).await? {
                    let key =
                        PageCacheKey::build(&next_url, AcceptClass::MarkdownNegotiate).key_hex();
                    if let Some((_, next_gen, revision)) =
                        ctx.lookup_page(key.clone(), now_unix_secs()).await
                    {
                        if next_gen == generation {
                            mirror_lookup = Some(CacheObservation::new(generation, key, revision));
                        }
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
    let evict_mirror = async || {
        if let Some(obs) = mirror_lookup.as_ref() {
            evict_cache_observation(ctx, obs.clone()).await;
        }
    };
    let (resp, digest) = match crate::fetch::inspect_response(resp, move |resp| {
        let binary_or_html = probe_is_binary_or_html(resp, true)?;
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
            return Ok(None);
        }
        Ok(Some(sha256_hex(&resp.body)))
    })
    .await
    {
        Ok(value) => value,
        Err(err) => {
            evict_mirror().await;
            return Err(err);
        }
    };
    let Some(digest) = digest else {
        evict_mirror().await;
        return Ok(None);
    };
    Ok(Some(MarkdownMirror {
        self_request,
        lookup: mirror_lookup,
        cached: false,
        url: url::Url::parse(&resp.final_url).unwrap_or(current_mirror),
        body: resp.body,
        body_sha256: Some(digest),
        content_type: resp.content_type,
        cache_evidence: resp.cache_evidence,
    }))
}

pub(super) async fn try_fetch_markdown_mirror(
    ctx: &dyn Acquisition,
    client: &TransportClient,
    req: MirrorDiscoveryRequest<'_>,
) -> Result<Option<MarkdownMirror>, FetchError> {
    let MirrorDiscoveryRequest {
        requested,
        final_url,
        advertised,
        already_negotiated,
        source_mode,
        respect_robots,
        max_bytes,
        authorized_origin,
        stateless_anonymous,
        public_only,
        mode,
    } = req;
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
            MirrorFetchRequest {
                mirror_url,
                authorized_origin,
                respect_robots,
                max_bytes,
                allow_plain_text: !self_request,
                self_request,
                stateless_anonymous,
                public_only,
                mode,
                page_host: final_url_parsed.host_str().unwrap_or_default(),
            },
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
                MirrorFetchRequest {
                    mirror_url: probe,
                    authorized_origin,
                    respect_robots,
                    max_bytes,
                    allow_plain_text: false,
                    self_request: false,
                    stateless_anonymous,
                    public_only,
                    mode,
                    page_host: final_url_parsed.host_str().unwrap_or_default(),
                },
            )
            .await;
        }
    }

    Ok(None)
}

pub(in crate::fetch) async fn try_fetch_feed_rewrite(
    ctx: &dyn Acquisition,
    effective_url: &url::Url,
    candidate: &FeedRewriteCandidate,
    options: &FetchOptions,
) -> Result<Option<AcquiredPage>, FetchError> {
    if options.public_only {
        ensure_public_only_url(&candidate.feed_url)?;
    }

    let feed_str = candidate.feed_url.as_str();
    if options.respect_robots
        && check_robots_url(
            ctx,
            feed_str,
            candidate.feed_url.host_str().unwrap_or(""),
            options.public_only,
        )
        .await
        .is_err()
    {
        return Ok(None);
    }

    let max_bytes = ctx
        .max_response_bytes()
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    let req_opts = RequestHeaderOptions {
        stateless_anonymous: true,
        public_only: options.public_only,
        named_host: effective_url.host_str().map(str::to_string),
        ..Default::default()
    };
    let client = ctx.client().map_err(FetchError::Transport)?;
    let resp = match execute_acquisition_get(
        ctx,
        &client,
        feed_str,
        AcquisitionGet {
            timeout: ctx.timeout(),
            max_bytes,
            options: &req_opts,
            authorized_origin: None,
            mode: AcquisitionMode::Standard,
        },
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            if is_terminal_acquisition_error(&err, false) {
                return Err(map_acquisition_error(feed_str, err, max_bytes));
            }
            if options.public_only
                && matches!(
                    transport_error_kind(&err),
                    Some(TransportErrorKind::RedirectBlocked)
                )
            {
                return Err(map_transport_error(feed_str, err, max_bytes));
            }
            return Ok(None);
        }
    };

    let requested = feed_str.to_owned();
    let (resp, classification) = crate::fetch::inspect_response(resp, move |resp| {
        super::probe_classification(resp, Some(&requested))
    })
    .await?;
    if let Some(classification) = classification {
        if matches!(resp.status, 403 | 429) {
            return Err(super::classification_error(
                resp.final_url,
                classification,
                &resp.diagnostics,
            )
            .expect("403/429 classification always yields FetchError"));
        }
    }

    if options.respect_robots && resp.final_url != feed_str {
        check_robots_url(
            ctx,
            &resp.final_url,
            candidate.feed_url.host_str().unwrap_or(""),
            options.public_only,
        )
        .await?;
    }

    let (resp, digest) = crate::fetch::inspect_response(resp, |resp| {
        if resp.status != 200
            || resp.is_html()
            || extract::has_positive_html_prefix(&resp.body, resp.content_type.as_deref())
            || extract::detect_binary_content_full(resp.content_type.as_deref(), &resp.body)
                .is_some()
        {
            return Ok(None);
        }

        let body_text = extract::decode_text_bytes_cow(&resp.body, resp.content_type.as_deref());
        if resp
            .content_type
            .as_deref()
            .is_none_or(|ct| ct.trim().is_empty())
            || !extract::feed::is_parseable_feed(&body_text, resp.content_type.as_deref())
        {
            return Ok(None);
        }

        Ok(Some(sha256_hex(&resp.body)))
    })
    .await?;
    let Some(digest) = digest else {
        return Ok(None);
    };
    let feed_final_url =
        url::Url::parse(&resp.final_url).unwrap_or_else(|_| candidate.feed_url.clone());

    let digest = verify_acquired_digest(digest, options.expected_sha256.as_deref())?;
    ctx.forget_site(&SiteCache::key(effective_url));

    Ok(Some(AcquiredPage {
        acquired_sha256: Some(digest),
        extract_base_url: Some(feed_final_url),
        ..AcquiredPage::new(
            resp.body,
            effective_url.to_string(),
            resp.status,
            resp.content_type,
            "feed_rewrite".to_string(),
            Some(resp.cache_evidence),
        )
    }))
}

/// Escalation-only SPA metadata API acquisition (`docs/89` §5.3).
///
/// Called strictly after an anonymous `--source auto` HTML response classified as
/// `incomplete_shell` and BEFORE browser (CEF/CDP) escalation. Uses honest `pleb/<version>`
/// User-Agent, stateless anonymous egress, `probe_classification` BEFORE JSON parsing
/// (terminating immediately with `FetchError::Challenge` on `200 OK` WAF/Cloudflare challenges),
/// and a strict `4 MiB` (`MAX_DATA_EXTRACT_BYTES`) cap with clean fallback (`Ok(None)`) on
/// non-challenge errors or oversized/malformed responses.
pub(super) async fn try_fetch_spa_api_escalation(
    ctx: &dyn Acquisition,
    req: &super::AcquireRequest<'_>,
    html_final_url: &url::Url,
    candidate: &crate::policy::SpaApiCandidate,
    html_evidence: &HttpCacheEvidence,
) -> Result<Option<AcquiredPage>, FetchError> {
    if ctx.is_authenticated()
        || req.collect_links
        || req.mode.is_public_capture()
        || req.disable_structured_api
        || req.source_mode != crate::policy::SourceMode::Auto
        || !matches!(
            req.render_mode,
            crate::policy::RenderMode::Auto | crate::policy::RenderMode::Cronet
        )
    {
        return Ok(None);
    }
    if req.public_only {
        ensure_public_only_url(&candidate.api_url)?;
    }
    if let AcquisitionMode::ScopedSearch(sites) = req.mode {
        if !crate::policy::in_any_read_scope(candidate.api_url.as_str(), sites) {
            return Ok(None);
        }
    }

    let api_str = candidate.api_url.as_str();
    if req.respect_robots
        && check_robots_url(
            ctx,
            api_str,
            candidate.api_url.host_str().unwrap_or(""),
            req.public_only,
        )
        .await
        .is_err()
    {
        return Ok(None);
    }

    let max_bytes = ctx
        .max_response_bytes()
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES)
        .min(crate::extract::data::MAX_DATA_EXTRACT_BYTES);
    let req_opts = RequestHeaderOptions {
        stateless_anonymous: true,
        public_only: req.public_only,
        product_user_agent: true,
        named_host: html_final_url.host_str().map(str::to_string),
        ..Default::default()
    };
    let client = ctx.client().map_err(FetchError::Transport)?;
    let resp = match execute_acquisition_get(
        ctx,
        &client,
        api_str,
        AcquisitionGet {
            timeout: ctx.timeout(),
            max_bytes,
            options: &req_opts,
            authorized_origin: None,
            mode: req.mode,
        },
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            if is_terminal_acquisition_error(&err, false) {
                return Err(map_acquisition_error(api_str, err, max_bytes));
            }
            if req.public_only
                && matches!(
                    transport_error_kind(&err),
                    Some(TransportErrorKind::RedirectBlocked)
                )
            {
                return Err(map_transport_error(api_str, err, max_bytes));
            }
            // Oversized (> 4 MiB), timeout, or network error: fall through cleanly to CEF/incomplete.
            return Ok(None);
        }
    };

    // Always run challenge classification BEFORE JSON parsing so 200 OK WAF challenges fail fast.
    let requested = api_str.to_owned();
    let (resp, classification) = crate::fetch::inspect_response(resp, move |resp| {
        super::probe_classification(resp, Some(&requested))
    })
    .await?;
    if let Some(ResponseClassification::Challenge {
        status,
        block_reason,
        reason,
    }) = classification
    {
        return Err(FetchError::Challenge {
            url: resp.final_url,
            status,
            block_reason,
            reason,
        });
    }
    if resp.status != 200
        || resp.body.is_empty()
        || resp.body.len() > crate::extract::data::MAX_DATA_EXTRACT_BYTES
    {
        return Ok(None);
    }

    if req.respect_robots && resp.final_url != api_str {
        if let Ok(final_parsed) = url::Url::parse(&resp.final_url) {
            if check_robots_url(
                ctx,
                &resp.final_url,
                final_parsed.host_str().unwrap_or(""),
                req.public_only,
            )
            .await
            .is_err()
            {
                return Ok(None);
            }
        }
    }

    // Verify valid JSON payload before admitting the escalated representation.
    let (resp, digest) = crate::fetch::inspect_response(resp, |resp| {
        let valid_json = serde_json::from_slice::<serde_json::Value>(&resp.body).is_ok();
        if !valid_json {
            return Ok(None);
        }
        Ok(Some(sha256_hex(&resp.body)))
    })
    .await?;
    let Some(digest) = digest else {
        return Ok(None);
    };

    let digest = verify_acquired_digest(digest, req.expected_sha256)?;
    let api_final_url =
        url::Url::parse(&resp.final_url).unwrap_or_else(|_| candidate.api_url.clone());
    let mut combined_ev = resp.cache_evidence;
    combined_ev.merge_hop(html_evidence);
    ctx.forget_site(&SiteCache::key(html_final_url));

    Ok(Some(AcquiredPage {
        acquired_sha256: Some(digest),
        extract_base_url: Some(api_final_url),
        escalated: true,
        ..AcquiredPage::new(
            resp.body,
            html_final_url.to_string(),
            resp.status,
            Some("application/json".to_string()),
            "structured_api".to_string(),
            Some(combined_ev),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_private::ensure_private_dir;
    use crate::policy::BlockReason;
    use crate::runtime::RuntimeConfig;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TempState(PathBuf);

    impl TempState {
        fn new() -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(7000);
            std::env::set_var("PLEB_NO_HOME_CEF", "1");
            std::env::set_var("PLEB_NO_KEYCHAIN", "1");
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/pleb-t-{}-{seq}", std::process::id()));
            ensure_private_dir(&path).unwrap();
            Self(path)
        }

        fn config(&self) -> RuntimeConfig {
            RuntimeConfig {
                state_dir: self.0.clone(),
                no_web_bot_auth: true,
                use_daemon: false,
                ..Default::default()
            }
        }
    }

    impl Drop for TempState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn feed_rewrite_handles_success_terminal_blocks_and_fallbacks() {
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
                    let saw_cookie = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("cookie:"));
                    let resp = match path {
                        "/ok.rss" => {
                            let body = r#"<?xml version="1.0" encoding="UTF-8"?><feed xmlns="http://www.w3.org/2005/Atom"><title>r/rust</title><entry><title>Hello</title><link href="https://www.reddit.com/r/rust/comments/abc/hello/"/><content type="html">Body text</content></entry></feed>"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/set-cookie-redir.rss" => "HTTP/1.1 302 Found\r\nLocation: /ok-no-cookie.rss\r\nSet-Cookie: sid=secret; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/ok-no-cookie.rss" => {
                            if saw_cookie {
                                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nleaked cookie".to_string()
                            } else {
                                let body = r#"<?xml version="1.0" encoding="UTF-8"?><feed xmlns="http://www.w3.org/2005/Atom"><title>r/rust</title><entry><title>Stateless</title><link href="https://www.reddit.com/r/rust/comments/abc/stateless/"/><content type="html">Clean</content></entry></feed>"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                        }
                        "/forbidden.rss" => "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndenied".to_string(),
                        "/ratelimit.rss" => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow".to_string(),
                        "/robots.txt" => {
                            let body = "User-agent: *\nDisallow: /disallowed/\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/redir-challenge.rss" => "HTTP/1.1 302 Found\r\nLocation: /disallowed/challenge.rss\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/disallowed/challenge.rss" => "HTTP/1.1 403 Forbidden\r\nCF-Mitigated: challenge\r\nContent-Type: text/html\r\nContent-Length: 15\r\nConnection: close\r\n\r\n<html>cf</html>".to_string(),
                        "/challenge.rss" => "HTTP/1.1 403 Forbidden\r\nCF-Mitigated: challenge\r\nContent-Type: text/html\r\nContent-Length: 15\r\nConnection: close\r\n\r\n<html>cf</html>".to_string(),
                        "/error-xml.rss" => {
                            let body = "<error>Unavailable</error>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/broken-xml.rss" => {
                            let body = "<feed><entry><title>broken";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/html.rss" => "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 30\r\nConnection: close\r\n\r\n<html><body>oops</body></html>".to_string(),
                        "/partial.txt" => "HTTP/1.1 206 Partial Content\r\nContent-Type: text/plain\r\nContent-Range: bytes 0-6/100\r\nContent-Length: 7\r\nConnection: close\r\n\r\npartial".to_string(),
                        "/missing.rss" => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let state = TempState::new();
        let ctx = RuntimeContext::new(state.config()).unwrap();
        let effective = url::Url::parse(&format!("http://{addr}/r/rust")).unwrap();
        let auto_opts = FetchOptions::default();

        // 1. Valid Atom feed returns AcquiredPage with strategy="feed_rewrite" and representation_url.
        let ok_cand = FeedRewriteCandidate {
            feed_url: url::Url::parse(&format!("http://{addr}/ok.rss")).unwrap(),
        };
        let page = try_fetch_feed_rewrite(&ctx, &effective, &ok_cand, &auto_opts)
            .await
            .unwrap()
            .expect("expected feed_rewrite page");
        assert_eq!(page.strategy, "feed_rewrite");
        assert_eq!(page.final_url, effective.as_str());
        assert_eq!(
            page.extract_base_url.as_ref().map(url::Url::as_str),
            Some(ok_cand.feed_url.as_str())
        );

        // 1b. Feed rewrite fetches remain stateless/anonymous across Set-Cookie redirect hops.
        let stateless_cand = FeedRewriteCandidate {
            feed_url: url::Url::parse(&format!("http://{addr}/set-cookie-redir.rss")).unwrap(),
        };
        let stateless_page = try_fetch_feed_rewrite(&ctx, &effective, &stateless_cand, &auto_opts)
            .await
            .unwrap()
            .expect("stateless feed_rewrite must succeed without forwarding Set-Cookie");
        assert_eq!(stateless_page.strategy, "feed_rewrite");
        let stateless_ev = stateless_page
            .cache_evidence
            .as_ref()
            .expect("cache evidence expected");
        assert!(stateless_ev.had_set_cookie_any_hop);
        assert!(!stateless_ev.transport_used_cookies);

        // 2. 403 is terminal (Blocked).
        let err_403 = try_fetch_feed_rewrite(
            &ctx,
            &effective,
            &FeedRewriteCandidate {
                feed_url: url::Url::parse(&format!("http://{addr}/forbidden.rss")).unwrap(),
            },
            &auto_opts,
        )
        .await
        .err()
        .expect("403 must be terminal");
        assert!(matches!(err_403, FetchError::Blocked { status: 403, .. }));

        // 3. 429 is terminal (RateLimited).
        let err_429 = try_fetch_feed_rewrite(
            &ctx,
            &effective,
            &FeedRewriteCandidate {
                feed_url: url::Url::parse(&format!("http://{addr}/ratelimit.rss")).unwrap(),
            },
            &auto_opts,
        )
        .await
        .err()
        .expect("429 must be terminal");
        assert!(matches!(
            err_429,
            FetchError::Blocked {
                status: 429,
                reason: BlockReason::RateLimited,
                ..
            }
        ));

        // 4. Challenge is terminal (Challenge).
        let err_chal = try_fetch_feed_rewrite(
            &ctx,
            &effective,
            &FeedRewriteCandidate {
                feed_url: url::Url::parse(&format!("http://{addr}/challenge.rss")).unwrap(),
            },
            &auto_opts,
        )
        .await
        .err()
        .expect("challenge must be terminal");
        assert!(matches!(err_chal, FetchError::Challenge { .. }));

        // 4b. Challenge after redirect to robots-disallowed path still reports Challenge before robots.
        let robots_opts = FetchOptions {
            respect_robots: true,
            ..Default::default()
        };
        let err_redir_chal = try_fetch_feed_rewrite(
            &ctx,
            &effective,
            &FeedRewriteCandidate {
                feed_url: url::Url::parse(&format!("http://{addr}/redir-challenge.rss")).unwrap(),
            },
            &robots_opts,
        )
        .await
        .err()
        .expect("redirected challenge must be terminal before robots check");
        assert!(matches!(err_redir_chal, FetchError::Challenge { .. }));

        // 5. HTML 200, 404, and invalid HTTP 200 XML payloads gracefully return Ok(None) for HTML fallback.
        for path in [
            "/html.rss",
            "/missing.rss",
            "/error-xml.rss",
            "/broken-xml.rss",
        ] {
            let res = try_fetch_feed_rewrite(
                &ctx,
                &effective,
                &FeedRewriteCandidate {
                    feed_url: url::Url::parse(&format!("http://{addr}{path}")).unwrap(),
                },
                &auto_opts,
            )
            .await
            .unwrap();
            assert!(res.is_none(), "expected Ok(None) for {path}");
        }

        // 6. Raw-source acquisition rejects unsolicited HTTP 206 Partial Content.
        let raw_206 = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("http://{addr}/partial.txt")).unwrap(),
            filename: "partial.txt".to_string(),
            kind: RawSourceKind::Code { language: None },
        };
        let raw_res = acquire_raw_source(
            &ctx,
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &raw_206,
                options: &auto_opts,
                authorized_origin: None,
                mode: AcquisitionMode::Standard,
            },
        )
        .await
        .unwrap();
        assert!(
            raw_res.is_none(),
            "raw_source candidate admission must reject unsolicited HTTP 206"
        );

        server.abort();
    }

    #[test]
    fn raw_representation_preserves_custody_and_revalidated_source() {
        let effective = url::Url::parse("https://example.org/org/repo").unwrap();
        let raw_url = url::Url::parse("https://example.org/org/repo").unwrap();
        let cand = RawSourceCandidate {
            raw_url: raw_url.clone(),
            filename: "README.md".to_string(),
            kind: RawSourceKind::Code {
                language: Some("markdown"),
            },
        };
        let ev = HttpCacheEvidence {
            verified_public_egress: true,
            transport_used_cookies: true,
            redirect_urls: vec!["https://example.org/hop1".to_string()],
            ..Default::default()
        };
        let repr = raw_representation(
            effective.as_str(),
            &effective,
            &cand,
            RawRepresentationData {
                raw_bytes: b"# Title\n\nBody text\n".to_vec(),
                raw_url: raw_url.to_string(),
                status_code: 200,
                content_type: Some("text/markdown".to_string()),
                acquired_sha256: "0".repeat(64),
                cache_evidence: ev.clone(),
                cached: true,
                revalidated: true,
            },
        );
        // representation_url is always preserved even when equal to final_url.
        assert_eq!(repr.representation_url.as_deref(), Some(raw_url.as_str()));
        assert_eq!(
            repr.acquisition_source,
            crate::history::AcquisitionSource::Revalidated
        );
        assert!(repr.cache_evidence.verified_public_egress);
        assert!(repr.cache_evidence.transport_used_cookies);
        assert_eq!(
            repr.cache_evidence.redirect_urls,
            vec!["https://example.org/hop1".to_string()]
        );
    }

    #[tokio::test]
    async fn spa_api_escalation_sends_product_ua_blocks_challenges_and_formats_correlated_metadata()
    {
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
                    let ua = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("user-agent:"))
                        .unwrap_or("");
                    let resp = match path {
                        "/api/v1/crates/serde" => {
                            let expected_ua = concat!("pleb/", env!("CARGO_PKG_VERSION"));
                            if !ua.contains(expected_ua) {
                                format!(
                                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nbad ua: {}",
                                    &ua[..ua.len().min(2)]
                                )
                            } else {
                                let body = r#"{"crate":{"name":"serde","max_stable_version":"1.0.219","newest_version":"2.0.0-alpha.1","description":"A generic serialization/deserialization framework","downloads":500000000,"documentation":"https://docs.rs/serde","repository":"https://github.com/serde-rs/serde"},"versions":[{"num":"2.0.0-alpha.1","yanked":true,"license":"MIT","rust_version":"1.85"},{"num":"1.0.219","yanked":false,"license":"MIT OR Apache-2.0","rust_version":"1.56"}]}"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                        }
                        "/challenge-200" => {
                            let body = "<html><head><title>Just a moment...</title></head><body><h1>Checking your browser</h1><script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1\"></script></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/not-found" => {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                        _ => {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let state = TempState::new();
        let ctx = RuntimeContext::new(state.config()).unwrap();
        let html_url = url::Url::parse(&format!("http://{addr}/crates/serde")).unwrap();
        let acq_req = super::super::AcquireRequest {
            override_client: None,
            parsed: &html_url,
            render_mode: crate::policy::RenderMode::Auto,
            source_mode: crate::policy::SourceMode::Auto,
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
        };

        // 1. Valid crates.io JSON succeeds with honest `pleb/<version>` UA and strategy="structured_api".
        let ok_cand = crate::policy::SpaApiCandidate {
            kind: crate::policy::SpaApiKind::CratesIo,
            api_url: url::Url::parse(&format!("http://{addr}/api/v1/crates/serde")).unwrap(),
        };
        let page = try_fetch_spa_api_escalation(
            &ctx,
            &acq_req,
            &html_url,
            &ok_cand,
            &HttpCacheEvidence::default(),
        )
        .await
        .unwrap()
        .expect("crates.io structured_api should succeed");
        assert_eq!(page.strategy, "structured_api");
        assert!(page.escalated);

        // Verify correlated crates.io formatter selects `max_stable_version` (1.0.219), NOT yanked versions[0]!
        let draft = crate::extract::spa_api::format_spa_api_draft(
            crate::extract::spa_api::SpaFormatterKind::CratesIo,
            &page.body,
            &crate::extract::ExtractOptions::default(),
        )
        .expect("crates.io formatter should parse payload");
        let doc = draft.finalize(&crate::extract::ExtractOptions::default(), false);
        assert!(doc.content.contains("# serde 1.0.219"), "{}", doc.content);
        assert!(
            doc.content.contains("1.56"),
            "expected MSRV of max_stable_version: {}",
            doc.content
        );
        assert!(doc.content.contains("omits page README prose"));
        assert!(doc
            .completeness
            .contains(crate::extract::CompletenessFlags::ALTERNATE_SUBSET));

        // 2. 200 OK WAF challenge terminates immediately with FetchError::Challenge (exit 2).
        let chal_cand = crate::policy::SpaApiCandidate {
            kind: crate::policy::SpaApiKind::CratesIo,
            api_url: url::Url::parse(&format!("http://{addr}/challenge-200")).unwrap(),
        };
        let err = try_fetch_spa_api_escalation(
            &ctx,
            &acq_req,
            &html_url,
            &chal_cand,
            &HttpCacheEvidence::default(),
        )
        .await
        .err()
        .expect("200 OK challenge must terminate immediately");
        assert!(matches!(err, FetchError::Challenge { .. }));
        assert_eq!(err.exit_code(), 2);

        // 3. Clean 404 falls through gracefully with Ok(None).
        let nf_cand = crate::policy::SpaApiCandidate {
            kind: crate::policy::SpaApiKind::CratesIo,
            api_url: url::Url::parse(&format!("http://{addr}/not-found")).unwrap(),
        };
        assert!(try_fetch_spa_api_escalation(
            &ctx,
            &acq_req,
            &html_url,
            &nf_cand,
            &HttpCacheEvidence::default(),
        )
        .await
        .unwrap()
        .is_none());

        // 4. Correlated OSV & npm formatters preserve relational rows and deprecated/withdrawn banners.
        let osv_json = br#"{"id":"GHSA-test-1","summary":"Multi-range vuln","withdrawn":"2026-01-01T00:00:00Z","aliases":["CVE-2026-0001"],"severity":[{"type":"CVSS_V3","score":"CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"}],"affected":[{"package":{"name":"pkg-one","ecosystem":"crates.io"},"ranges":[{"type":"SEMVER","events":[{"introduced":"1.0.0"},{"fixed":"1.2.3"}]}]},{"package":{"name":"pkg-two","ecosystem":"npm"},"ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"last_affected":"2.4.0"}]}]}],"details":"Full technical details."}"#;
        let osv_doc = crate::extract::spa_api::format_spa_api_draft(
            crate::extract::spa_api::SpaFormatterKind::Osv,
            osv_json,
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap()
        .finalize(&crate::extract::ExtractOptions::default(), false);
        assert!(osv_doc.content.contains("WITHDRAWN (2026-01-01T00:00:00Z)"));
        assert!(osv_doc
            .content
            .contains("| pkg-one | crates.io | SEMVER | 1.0.0 | fixed: 1.2.3 |"));
        assert!(osv_doc
            .content
            .contains("| pkg-two | npm | SEMVER | 0 | last_affected: 2.4.0 |"));
        assert!(osv_doc
            .completeness
            .contains(crate::extract::CompletenessFlags::ALTERNATE_SUBSET));

        let npm_json = br#"{"name":"@scope/demo","version":"3.1.0","deprecated":"Use @scope/demo-v2 instead","description":"Demo pkg","license":"MIT","engines":{"node":">=18"},"dependencies":{"chalk":"^5.0.0"}}"#;
        let npm_doc = crate::extract::spa_api::format_spa_api_draft(
            crate::extract::spa_api::SpaFormatterKind::Npm,
            npm_json,
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap()
        .finalize(&crate::extract::ExtractOptions::default(), false);
        assert!(npm_doc
            .content
            .contains("DEPRECATED: Use @scope/demo-v2 instead"));
        assert!(npm_doc.content.contains("@scope/demo@3.1.0"));
        assert!(npm_doc.content.contains("omits page README prose"));

        server.abort();
    }
}
