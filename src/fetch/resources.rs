use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

use super::acquire::{ensure_public_only_url, map_transport_error};
use super::{
    execute_ctx_http_get, sanitize_diagnostic_origin, stage_for_ctx, FetchError, FetchOptions,
    MAX_STAGED_ARTIFACTS, MAX_SUBRESOURCE_BYTES, MAX_TRANSCRIPT_FETCHES,
};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose};
use crate::extract::{
    self, ExtractOptions, ExtractionScope, OutputFormat, ResourceDescriptor, ResourceKind,
    ResourceSalience,
};
use crate::policy::{compute_safe_referer, is_safe_subresource_url, ResourcePolicy};
use crate::runtime::Acquisition;
use crate::surface::Surface;
use crate::transport::{transport_error_kind, HttpResponse, RequestHeaderOptions, SubresourceDest};

/// Formats the one-line `Resources:` summary with an action spelled for `surface`.
pub fn format_resource_cue(resources: &[ResourceDescriptor], surface: Surface) -> Option<String> {
    format_resource_cue_with_details(resources, surface, true)
}

pub fn format_resource_cue_with_details(
    resources: &[ResourceDescriptor],
    surface: Surface,
    include_details: bool,
) -> Option<String> {
    let kind_order = [
        (ResourceKind::Diagram, "diagram", "diagrams"),
        (ResourceKind::Transcript, "transcript", "transcripts"),
        (ResourceKind::Document, "document", "documents"),
        (ResourceKind::Dataset, "dataset", "datasets"),
        (ResourceKind::Schema, "schema", "schemas"),
        (ResourceKind::Image, "image", "images"),
    ];

    let mut parts = Vec::new();
    for (kind, singular, plural) in kind_order {
        let matching = resources.iter().filter(|r| {
            (r.salience == ResourceSalience::High || kind == ResourceKind::Transcript)
                && r.kind == kind
        });
        let count = matching.clone().count();
        if count > 0 {
            let word = if count == 1 { singular } else { plural };
            let mut part = format!("{count} {word}");
            if include_details {
                let ids: Vec<_> = matching.map(|r| r.identifier.as_str()).collect();
                part.push_str(&format!(" ({})", ids.join(", ")));
            }
            parts.push(part);
        }
    }

    if parts.is_empty() {
        return None;
    }
    let manifest = surface.setting("resources", "manifest");
    let transcripts = resources.iter().any(|r| r.kind == ResourceKind::Transcript);
    let hint = match surface {
        Surface::CliExtract | Surface::McpExtract if transcripts => format!(
            "pass {manifest} or {}",
            surface.fetch_action("resources", "transcripts")
        ),
        Surface::CliExtract | Surface::McpExtract => format!("pass {manifest}"),
        _ => {
            let stage = surface.setting("stage_resources", "<ids>");
            if transcripts {
                format!(
                    "{}, {manifest}, or {stage}",
                    surface.fetch_action("resources", "transcripts")
                )
            } else {
                format!("pass {manifest} or {stage}")
            }
        }
    };
    Some(format!("Resources: {} — {hint}", parts.join(", ")))
}

pub fn format_staged_resources_line(resources: &[ResourceDescriptor]) -> Option<String> {
    format_staged_resources_line_with_details(resources, true)
}

pub fn format_staged_resources_line_with_details(
    resources: &[ResourceDescriptor],
    include_details: bool,
) -> Option<String> {
    if !include_details {
        let count = resources.iter().filter(|r| r.staged_path.is_some()).count();
        let noun = if count == 1 { "resource" } else { "resources" };
        return (count > 0).then(|| format!("Staged: {count} {noun}"));
    }

    let parts: Vec<String> = resources
        .iter()
        .filter_map(|r| {
            r.staged_path
                .as_deref()
                .map(|p| format!("{}={p}", r.identifier))
        })
        .collect();
    (!parts.is_empty()).then(|| format!("Staged: {}", parts.join(", ")))
}

pub(super) fn infer_subresource_dest(url: &url::Url) -> SubresourceDest {
    let lower = url.path().to_ascii_lowercase();
    if [
        ".png", ".jpg", ".jpeg", ".webp", ".gif", ".svg", ".avif", ".bmp", ".ico",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        SubresourceDest::Image
    } else {
        SubresourceDest::Asset
    }
}

pub(super) fn record_staged_artifact(
    res: &mut ResourceDescriptor,
    staged: crate::artifacts::StagedArtifact,
    staged_lines: &mut Vec<String>,
) -> String {
    let staged_path = staged.path.display().to_string();
    res.staged_path = Some(staged_path.clone());
    res.byte_count = Some(staged.byte_count);
    res.content_type = staged.content_type;
    res.acquired_sha256 = Some(staged.acquired_sha256);
    staged_lines.push(format!(
        "- **{}** ({}, {} bytes): `{}`",
        res.identifier,
        res.kind.as_str(),
        staged.byte_count,
        staged_path
    ));
    staged_path
}

pub(crate) async fn join_all_futures<T, F>(futs: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    let mut pinned: Vec<std::pin::Pin<Box<F>>> = futs.into_iter().map(Box::pin).collect();
    let mut results: Vec<Option<T>> = (0..pinned.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, fut) in pinned.iter_mut().enumerate() {
            if results[i].is_none() {
                match fut.as_mut().poll(cx) {
                    std::task::Poll::Ready(val) => results[i] = Some(val),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    results.into_iter().flatten().collect()
}

pub(super) fn host_semaphore(
    map: &Mutex<HashMap<String, Arc<Semaphore>>>,
    host: String,
) -> Arc<Semaphore> {
    let mut guard = map.lock().expect("host semaphore map poisoned");
    Arc::clone(
        guard
            .entry(host)
            .or_insert_with(|| Arc::new(Semaphore::new(2))),
    )
}

struct SelectedSubresource {
    index: usize,
    url: url::Url,
    kind: ResourceKind,
    explicit: bool,
}

enum SubresourceFetchOutcome {
    Fetched(SelectedSubresource, Box<HttpResponse>),
    Skipped,
    ExplicitError(FetchError),
}

async fn fetch_single_subresource(
    ctx: &dyn Acquisition,
    final_url: &url::Url,
    authorized_origin: Option<&CanonicalOrigin>,
    item: SelectedSubresource,
    max_sub_bytes: usize,
    respect_robots: bool,
    public_only: bool,
) -> SubresourceFetchOutcome {
    let explicit = item.explicit;
    if respect_robots {
        let Ok(robots_client) = ctx.robots_client() else {
            return SubresourceFetchOutcome::Skipped;
        };
        let page_host = final_url.host_str().unwrap_or_default();
        if let Err(err) = robots_client.check_destination(&item.url, page_host).await {
            return if explicit {
                SubresourceFetchOutcome::ExplicitError(FetchError::Transport(err))
            } else {
                SubresourceFetchOutcome::Skipped
            };
        }
        if !ctx
            .robots()
            .is_allowed_with_policy(&robots_client, item.url.as_str(), public_only)
            .await
        {
            return SubresourceFetchOutcome::Skipped;
        }
    }
    let client = match ctx.client() {
        Ok(client) => client,
        Err(err) => {
            return if explicit {
                SubresourceFetchOutcome::ExplicitError(FetchError::Transport(err))
            } else {
                SubresourceFetchOutcome::Skipped
            };
        }
    };
    let req_opts = RequestHeaderOptions {
        accept_markdown: false,
        referer: compute_safe_referer(final_url, &item.url),
        subresource_dest: Some(match item.kind {
            ResourceKind::Diagram | ResourceKind::Image => SubresourceDest::Image,
            _ => SubresourceDest::Asset,
        }),
        public_only,
        named_host: final_url.host_str().map(str::to_string),
        ..Default::default()
    };
    match execute_ctx_http_get(
        ctx,
        &client,
        item.url.as_str(),
        super::CtxHttpGetRequest {
            timeout: ctx.timeout(),
            max_body_bytes: max_sub_bytes,
            opts: &req_opts,
            purpose: RequestPurpose::Subresource,
            authorized_origin,
            explicit_initiating_site: None,
        },
    )
    .await
    {
        Ok(resp)
            if (item.kind == ResourceKind::Transcript && resp.status == 200)
                || (item.kind != ResourceKind::Transcript
                    && (200..300).contains(&resp.status)
                    && resp.status != 206) =>
        {
            SubresourceFetchOutcome::Fetched(item, Box::new(resp))
        }
        Ok(resp) => {
            if ctx.is_authenticated() {
                crate::log::debug!(
                    "skipping authenticated subresource origin={} status={}",
                    sanitize_diagnostic_origin(item.url.as_str()),
                    resp.status,
                );
                if explicit {
                    return SubresourceFetchOutcome::ExplicitError(FetchError::HttpError {
                        url: resp.final_url,
                        status: resp.status,
                    });
                }
            } else {
                crate::log::debug!(
                    "Skipping subresource {} with HTTP {}",
                    item.url,
                    resp.status
                );
            }
            SubresourceFetchOutcome::Skipped
        }
        Err(err) => {
            if ctx.is_authenticated() {
                crate::log::debug!(
                    "skipping authenticated subresource on transport error origin={} kind={:?}",
                    sanitize_diagnostic_origin(item.url.as_str()),
                    transport_error_kind(&err),
                );
                if explicit {
                    return SubresourceFetchOutcome::ExplicitError(map_transport_error(
                        item.url.as_str(),
                        err,
                        max_sub_bytes,
                    ));
                }
            } else {
                crate::log::debug!("Skipping subresource {} on error: {}", item.url, err);
            }
            SubresourceFetchOutcome::Skipped
        }
    }
}

fn transcript_warning(body: &[u8], anonymous_timedtext: bool) -> Option<String> {
    if !std::str::from_utf8(body).ok()?.trim().is_empty() {
        return None;
    }
    if anonymous_timedtext && body.is_empty() {
        return Some("Anonymous YouTube timedtext returned 0 bytes (HTTP 200). --render cef cannot bypass YouTube's session gate. Look for a linked transcript or companion docs.".into());
    }
    Some(format!("transcript track returned empty body (HTTP 200, {} bytes). The upstream service may require an interactive browser session.", body.len()))
}

fn merge_track_warning(
    warning: &mut Option<String>,
    seen: &mut HashSet<(bool, usize)>,
    url: &url::Url,
    authenticated: bool,
    body: &[u8],
) {
    let timedtext = !authenticated && extract::youtube::is_timedtext(url);
    super::merge_warning(
        warning,
        transcript_warning(body, timedtext).filter(|_| seen.insert((timedtext, body.len()))),
    );
}

fn select_resources(
    resources: &[ResourceDescriptor],
    final_url: &url::Url,
    authorized_origin: Option<&CanonicalOrigin>,
    options: &FetchOptions,
) -> (Vec<SelectedSubresource>, Vec<String>) {
    let explicit_tokens: Vec<_> = options
        .stage_resources
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let explicit_ids: HashSet<_> = explicit_tokens.iter().copied().collect();
    if matches!(
        options.resources,
        ResourcePolicy::None | ResourcePolicy::Manifest
    ) && explicit_ids.is_empty()
    {
        return (Vec::new(), Vec::new());
    }
    let mut matched_explicit: HashSet<&str> = HashSet::new();
    let mut selected = Vec::new();
    let mut transcript_count = 0usize;
    let mut staged_count = 0usize;

    // Spend acquisition slots on explicit selections before automatic matches.
    let candidates = resources.iter().enumerate();
    let requested = |(_, res): &(usize, &ResourceDescriptor)| {
        explicit_ids.contains(res.identifier.as_str()) || explicit_ids.contains(res.url.as_str())
    };
    for (index, res) in candidates
        .clone()
        .filter(requested)
        .chain(candidates.filter(|item| !requested(item)))
    {
        let matched_by_id = explicit_ids.contains(res.identifier.as_str());
        let matched_by_url = explicit_ids.contains(res.url.as_str());
        let explicit = matched_by_id || matched_by_url;
        let policy_match = match options.resources {
            ResourcePolicy::Transcripts => res.kind == ResourceKind::Transcript,
            ResourcePolicy::Diagrams => {
                res.kind == ResourceKind::Diagram && res.salience == ResourceSalience::High
            }
            ResourcePolicy::All => {
                res.kind == ResourceKind::Transcript
                    || (res.salience == ResourceSalience::High
                        && matches!(
                            res.kind,
                            ResourceKind::Diagram
                                | ResourceKind::Document
                                | ResourceKind::Dataset
                                | ResourceKind::Schema
                        ))
            }
            ResourcePolicy::None | ResourcePolicy::Manifest => false,
        };

        if !(explicit || policy_match) {
            continue;
        }
        let Ok(res_url) = url::Url::parse(&res.url) else {
            continue;
        };
        if !is_safe_subresource_url(final_url, &res_url) {
            continue;
        }
        if options.public_only && ensure_public_only_url(&res_url).is_err() {
            continue;
        }
        // Under AuthenticatedRuntime, only exact authorized-origin subresources
        // are fetched automatically.
        if let Some(auth_origin) = authorized_origin {
            if CanonicalOrigin::from_url(&res_url).ok().as_ref() != Some(auth_origin) {
                continue;
            }
        }

        if res.kind == ResourceKind::Transcript {
            if transcript_count >= MAX_TRANSCRIPT_FETCHES {
                continue;
            }
            if explicit && staged_count >= MAX_STAGED_ARTIFACTS {
                continue;
            }
            transcript_count += 1;
            if explicit {
                staged_count += 1;
            }
        } else {
            if staged_count >= MAX_STAGED_ARTIFACTS {
                continue;
            }
            staged_count += 1;
        }

        if matched_by_id {
            matched_explicit.insert(res.identifier.as_str());
        }
        if matched_by_url {
            matched_explicit.insert(res.url.as_str());
        }
        selected.push(SelectedSubresource {
            index,
            url: res_url,
            kind: res.kind,
            explicit,
        });
    }

    let mut missing_explicit: Vec<String> = Vec::new();
    for token in explicit_tokens {
        if !matched_explicit.contains(token) && !missing_explicit.iter().any(|m| m == token) {
            missing_explicit.push(token.to_string());
        }
    }

    (selected, missing_explicit)
}

pub(super) struct EnrichmentOutcome {
    pub(super) missing_explicit: Vec<String>,
    pub(super) completeness: extract::CompletenessFlags,
}

pub(super) async fn enrich_document_resources(
    ctx: &dyn Acquisition,
    final_url: &url::Url,
    authorized_origin: Option<&CanonicalOrigin>,
    content: &mut String,
    resources: &mut [ResourceDescriptor],
    warning: &mut Option<String>,
    options: &FetchOptions,
) -> std::result::Result<EnrichmentOutcome, FetchError> {
    let (selected, missing_explicit) =
        select_resources(resources, final_url, authorized_origin, options);
    if selected.is_empty() {
        return Ok(EnrichmentOutcome {
            missing_explicit,
            completeness: extract::CompletenessFlags::empty(),
        });
    }
    let selected_transcripts = selected
        .iter()
        .filter(|item| item.kind == ResourceKind::Transcript)
        .count();

    let max_sub_bytes = ctx
        .max_response_bytes()
        .map(|limit| limit.min(MAX_SUBRESOURCE_BYTES))
        .unwrap_or(MAX_SUBRESOURCE_BYTES);
    let respect_robots = options.respect_robots;
    let public_only = options.public_only;

    let fetched: Vec<SubresourceFetchOutcome> = if ctx.is_authenticated() {
        let mut results = Vec::with_capacity(selected.len());
        for item in selected {
            results.push(
                fetch_single_subresource(
                    ctx,
                    final_url,
                    authorized_origin,
                    item,
                    max_sub_bytes,
                    respect_robots,
                    public_only,
                )
                .await,
            );
        }
        results
    } else {
        // Pre-warm signer cache once so invalid Web Bot Auth config fails loud.
        for item in &selected {
            if ctx
                .resolve_web_bot_auth_signer_for_url(&item.url)
                .await
                .map_err(FetchError::Transport)?
                .is_some()
            {
                break;
            }
        }
        let host_sems: Mutex<HashMap<String, Arc<Semaphore>>> = Mutex::new(HashMap::new());
        let futs = selected
            .into_iter()
            .map(|item| {
                let host_key = item
                    .url
                    .host_str()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let sem = host_semaphore(&host_sems, host_key);
                async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return SubresourceFetchOutcome::Skipped;
                    };
                    fetch_single_subresource(
                        ctx,
                        final_url,
                        authorized_origin,
                        item,
                        max_sub_bytes,
                        respect_robots,
                        public_only,
                    )
                    .await
                }
            })
            .collect();
        join_all_futures(futs).await
    };
    let suppress_staging_markup =
        options.extract.find.is_some() || options.extract.structure.is_some();
    let mut staged_lines: Vec<String> = Vec::new();
    let transcript_opts = ExtractOptions {
        format: if options.extract.format == OutputFormat::Text {
            OutputFormat::Text
        } else {
            OutputFormat::Markdown
        },
        scope: ExtractionScope::Clean,
        include_images: false,
        include_links: false,
        ..Default::default()
    };

    let mut empty_tracks = std::collections::HashSet::new();
    let mut completeness = extract::CompletenessFlags::empty();
    let mut delivered_transcripts = 0usize;
    for outcome in fetched {
        let (item, resp) = match outcome {
            SubresourceFetchOutcome::Fetched(item, resp) => (item, *resp),
            SubresourceFetchOutcome::Skipped => continue,
            SubresourceFetchOutcome::ExplicitError(err) => return Err(err),
        };
        let res_final_url = url::Url::parse(&resp.final_url).unwrap_or_else(|_| item.url.clone());

        if item.kind == ResourceKind::Transcript {
            merge_track_warning(
                warning,
                &mut empty_tracks,
                &res_final_url,
                ctx.is_authenticated(),
                &resp.body,
            );
            let opts = transcript_opts.clone();
            let (resp, parsed) = super::inspect_response(resp, move |resp| {
                Ok(extract::transcript::extract_validated_transcript(
                    &resp.body,
                    resp.content_type.as_deref(),
                    &opts,
                ))
            })
            .await?;
            let Some((doc, format)) = parsed else {
                crate::log::debug!(
                    "Skipping invalid transcript subresource {}",
                    sanitize_diagnostic_origin(res_final_url.as_str()),
                );
                continue;
            };
            let mut track_flags = doc.completeness;
            if doc.truncated {
                track_flags |= extract::CompletenessFlags::UPSTREAM_CLIPPED;
            }
            let track_incomplete = !track_flags.is_empty();
            completeness |= track_flags;
            let text = doc.content.trim();
            if !track_incomplete {
                delivered_transcripts += 1;
            }
            let rendered = if options.extract.format == OutputFormat::Markdown {
                extract::escape_md_link_brackets(text)
            } else {
                std::borrow::Cow::Borrowed(text)
            };
            if suppress_staging_markup {
                content.push_str("\n\n");
                content.push_str(&rendered);
            } else {
                let raw_label = resources[item.index]
                    .label
                    .as_deref()
                    .unwrap_or(&resources[item.index].identifier);
                let label = if options.extract.format == OutputFormat::Markdown {
                    extract::escape_md_link_brackets(raw_label)
                } else {
                    std::borrow::Cow::Borrowed(raw_label)
                };
                content.push_str(&format!("\n\n## Media Transcript: {label}\n\n{rendered}"));
            }
            if item.explicit {
                let declared_mime = extract::extract_mime(resp.content_type.as_deref());
                let staging_ct = format.staging_mime(declared_mime.as_deref());
                match stage_for_ctx(
                    ctx,
                    &res_final_url,
                    Some(staging_ct),
                    resp.body,
                    Some(ResourceKind::Transcript),
                )
                .await
                {
                    Ok(staged) => {
                        record_staged_artifact(
                            &mut resources[item.index],
                            staged,
                            &mut staged_lines,
                        );
                    }
                    Err(err) if ctx.is_authenticated() => return Err(FetchError::Transport(err)),
                    Err(_) => {}
                }
            }
            continue;
        }

        match stage_for_ctx(
            ctx,
            &res_final_url,
            resp.content_type.as_deref(),
            resp.body,
            Some(item.kind),
        )
        .await
        {
            Ok(staged) => {
                let res = &mut resources[item.index];
                let staged_path = record_staged_artifact(res, staged, &mut staged_lines);
                if !suppress_staging_markup && options.extract.format == OutputFormat::Markdown {
                    let needle = format!("({})", res.url);
                    if content.contains(&needle) {
                        *content = content.replace(&needle, &format!("({staged_path})"));
                    }
                }
            }
            Err(err) => {
                if ctx.is_authenticated() {
                    if item.explicit {
                        return Err(FetchError::Transport(err));
                    }
                    crate::log::debug!(
                        "skipping authenticated resource staging origin={}",
                        sanitize_diagnostic_origin(item.url.as_str()),
                    );
                } else {
                    crate::log::debug!("Skipping staging for {}: {}", item.url, err);
                }
            }
        }
    }

    if delivered_transcripts < selected_transcripts {
        completeness |= extract::CompletenessFlags::TRANSCRIPT_OMITTED;
    }

    if !suppress_staging_markup && !staged_lines.is_empty() {
        content.push_str("\n\n## Staged Resources\n\n");
        content.push_str(&staged_lines.join("\n"));
    }
    Ok(EnrichmentOutcome {
        missing_explicit,
        completeness,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_tracks_and_other_origins_keep_distinct_diagnostics() {
        let youtube = "https://www.youtube.com/api/timedtext?v=test"
            .parse()
            .unwrap();
        let other = "https://media.example.org/api/timedtext".parse().unwrap();
        let mut seen = HashSet::new();
        let mut warning = None;
        for _ in 0..2 {
            merge_track_warning(&mut warning, &mut seen, &youtube, false, b"");
        }
        assert_eq!(warning, transcript_warning(b"", true));
        for (url, authenticated) in [(&other, false), (&youtube, true)] {
            let mut generic = None;
            let mut seen = HashSet::new();
            merge_track_warning(&mut generic, &mut seen, url, authenticated, b"WEBVTT");
            assert!(generic.is_none());
            merge_track_warning(&mut generic, &mut seen, url, authenticated, b"");
            assert_eq!(generic, transcript_warning(b"", false));
        }
        merge_track_warning(&mut warning, &mut seen, &other, false, b"");
        assert!(warning
            .unwrap()
            .contains("transcript track returned empty body"));
    }

    #[test]
    fn empty_track_is_diagnosed() {
        let warning = transcript_warning(b"", true).unwrap();
        assert!(
            warning.contains("timedtext returned 0 bytes")
                && warning.contains("--render cef cannot bypass")
        );
        for (host, expected) in [("www.youtube.com", true), ("notyoutube.com", false)] {
            let url = url::Url::parse(&format!("https://{host}/api/timedtext?v=test")).unwrap();
            assert_eq!(extract::youtube::is_timedtext(&url), expected);
        }
        assert!(transcript_warning(b"", false)
            .unwrap()
            .contains("HTTP 200, 0 bytes"));
        assert!(transcript_warning(b" \n", false).is_some());
        assert!(transcript_warning(b"WEBVTT", false).is_none());
    }

    #[test]
    fn explicit_fifth_caption_precedes_automatic_tracks() {
        let url = url::Url::parse("https://example.org/video").unwrap();
        let tracks: Vec<_> = (0..5)
            .map(|n| ResourceDescriptor {
                identifier: format!("r{n}"),
                kind: ResourceKind::Transcript,
                url: format!("https://example.org/{n}.vtt"),
                salience: ResourceSalience::High,
                mime_hint: None,
                section_heading: None,
                label: None,
                dimensions: None,
                staged_path: None,
                byte_count: None,
                content_type: None,
                acquired_sha256: None,
            })
            .collect();
        let options = FetchOptions {
            resources: ResourcePolicy::Transcripts,
            stage_resources: vec!["r4".into()],
            ..Default::default()
        };
        let (selected, missing) = select_resources(&tracks, &url, None, &options);
        assert!(missing.is_empty());
        assert_eq!(
            selected.iter().map(|s| s.index).collect::<Vec<_>>(),
            [4, 0, 1, 2]
        );
        assert!(selected[0].explicit);
    }
}
